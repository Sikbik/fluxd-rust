mod prepared_roots;

use super::tests::make_tx;
use super::*;
use fluxd_primitives::transaction::{TxIn, TxOut};
use fluxd_storage::memory::MemoryStore;
use fluxd_storage::overlay::WriteOverlayStore;
use fluxd_storage::{PrefixVisitor, ReadSnapshot, ScanResult};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Receiver, Sender};

#[derive(Debug, PartialEq)]
enum Pause {
    Read(Column),
    SpendRead,
    Scanned(Column),
    Written,
    Snapshot,
}

enum Fault {
    BeforeWrite,
    AfterWrite,
    Scan,
}

#[derive(Default)]
pub(super) struct TestStore {
    inner: MemoryStore,
    height_reads: std::sync::atomic::AtomicUsize,
    utxo_reads: AtomicU64,
    pub(super) record_reads: AtomicU64,
    pause: Mutex<Option<(Pause, Sender<()>, Receiver<()>)>>,
    fault: Mutex<Option<Fault>>,
}

impl TestStore {
    // Pause only after the backend has released its own locks. Channels impose
    // the exact interleaving. Timeouts just bound a regression that deadlocks.
    fn during<T: Send>(
        &self,
        at: Pause,
        operation: impl FnOnce() -> T + Send,
        interleave: impl FnOnce(),
    ) -> T {
        let (reached, wait) = channel();
        let (resume, go) = channel();
        *self.pause.lock().unwrap() = Some((at, reached, go));
        std::thread::scope(|scope| {
            let task = scope.spawn(operation);
            wait.recv_timeout(Duration::from_secs(10)).unwrap();
            interleave();
            resume.send(()).unwrap();
            task.join().unwrap()
        })
    }

    fn checkpoint(&self, at: Pause) {
        let gate = self
            .pause
            .lock()
            .unwrap()
            .take_if(|(point, _, _)| *point == at);
        if let Some((_, reached, go)) = gate {
            reached.send(()).unwrap();
            go.recv_timeout(Duration::from_secs(10)).unwrap();
        }
    }
}

impl KeyValueStore for TestStore {
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if column == Column::HeightIndex {
            self.height_reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if column == Column::Utxo {
            self.utxo_reads.fetch_add(1, AtomicOrdering::Relaxed);
        }
        if column == Column::Fluxnode {
            self.record_reads.fetch_add(1, AtomicOrdering::Relaxed);
        }
        let value = self.inner.get(column, key)?;
        self.checkpoint(Pause::Read(column));
        if column == Column::Utxo && key == outpoint_key_bytes(&outpoint()).as_bytes() {
            self.checkpoint(Pause::SpendRead);
        }
        Ok(value)
    }

    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.inner.put(column, key, value)
    }

    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
        self.inner.delete(column, key)
    }

    fn scan_prefix(&self, column: Column, prefix: &[u8]) -> Result<ScanResult, StoreError> {
        self.inner.scan_prefix(column, prefix)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        self.inner.for_each_prefix(column, prefix, visitor)?;
        self.checkpoint(Pause::Scanned(column));
        if self
            .fault
            .lock()
            .unwrap()
            .take_if(|f| matches!(f, Fault::Scan))
            .is_some()
        {
            return Err(StoreError::Backend("injected scan failure".into()));
        }
        Ok(())
    }

    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        let fault = self.fault.lock().unwrap().take();
        if matches!(fault, Some(Fault::BeforeWrite)) {
            return Err(StoreError::Backend("injected write failure".into()));
        }
        self.inner.write_batch(batch)?;
        self.checkpoint(Pause::Written);
        if matches!(fault, Some(Fault::AfterWrite)) {
            return Err(StoreError::Backend("injected late write failure".into()));
        }
        Ok(())
    }

    fn snapshot(&self) -> Box<dyn ReadSnapshot> {
        let snapshot = self.inner.snapshot();
        self.checkpoint(Pause::Snapshot);
        snapshot
    }
}

pub(super) fn test_state<S: KeyValueStore>(store: S) -> (tempfile::TempDir, ChainState<S>) {
    let dir = tempfile::tempdir().unwrap();
    let blocks = FlatFileStore::new(dir.path(), 1_000_000).unwrap();
    let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 1_000_000).unwrap();
    let state = ChainState::new_with_utxo_cache_capacity_and_options(
        Arc::new(store),
        blocks,
        undo,
        16,
        ChainStateOptions {
            prune_undo: false,
            ..ChainStateOptions::standard()
        },
    );
    (dir, state)
}

fn coin(value: i64) -> UtxoEntry {
    UtxoEntry {
        value,
        height: 2,
        tx_version: None,
        is_coinbase: true,
        script_pubkey: vec![0x51],
    }
}

fn outpoint() -> OutPoint {
    OutPoint {
        hash: [0x20; 32],
        index: 1,
    }
}

fn header(height: i32) -> HeaderEntry {
    HeaderEntry {
        prev_hash: [0; 32],
        skip_hash: [0; 32],
        height,
        time: 1,
        bits: 1,
        chainwork: [0; 32],
        status: status_with_header(0),
    }
}

fn record(last_paid_height: u32) -> FluxnodeRecord {
    FluxnodeRecord {
        collateral: outpoint(),
        status: FluxnodeStatus::Confirmed,
        tier: 1,
        start_height: 1,
        confirmed_height: 2,
        last_confirmed_height: 3,
        last_paid_height,
        collateral_value: 10,
        operator_pubkey: KeyId([2; 32]),
        collateral_pubkey: None,
        p2sh_script: None,
        delegates: None,
        ip: String::new(),
        ip_raw: None,
    }
}

#[test]
fn old_point_reads_cannot_repopulate_committed_caches() {
    let (_dir, cs) = test_state(TestStore::default());
    let store = cs.store();
    let key = outpoint_key_bytes(&outpoint());
    let hash = [0x10; 32];
    let mut seed = WriteBatch::new();
    cs.index.put_header(&mut seed, &hash, &header(2));
    cs.utxos.put(&mut seed, &outpoint(), &coin(7));
    seed.put(Column::FluxnodeKey, hash, [1; 32]);
    store.write_batch(&seed).unwrap();

    let mut spent = WriteBatch::new();
    cs.utxos.delete(&mut spent, &outpoint());
    let observed = store.during(
        Pause::Read(Column::Utxo),
        || cs.utxo_entry(&outpoint()),
        || cs.commit_batch(spent).unwrap(),
    );
    assert_eq!(observed.unwrap(), Some(coin(7)));
    assert!(cs
        .utxo_entry_for_spend(key, &mut UtxoCacheStats::default())
        .unwrap()
        .is_none());
    assert!(cs.utxo_entry(&outpoint()).unwrap().is_none());

    let mut changed = WriteBatch::new();
    cs.index.put_header(&mut changed, &hash, &header(3));
    store
        .during(
            Pause::Read(Column::HeaderIndex),
            || cs.header_entry(&hash),
            || cs.commit_batch(changed).unwrap(),
        )
        .unwrap();
    assert_eq!(cs.header_entry(&hash).unwrap().unwrap().height, 3);

    let mut changed = WriteBatch::new();
    changed.delete(Column::FluxnodeKey, hash);
    store
        .during(
            Pause::Read(Column::FluxnodeKey),
            || cs.fluxnode_key(KeyId(hash)),
            || cs.commit_batch(changed).unwrap(),
        )
        .unwrap();
    assert_eq!(cs.fluxnode_key(KeyId(hash)).unwrap(), None);

    // Even an observed absence is cached for these columns.
    let stats = UtxoStats {
        txouts: 1,
        total_amount: 17,
    };
    let mut changed = WriteBatch::new();
    changed.put(Column::Meta, UTXO_STATS_KEY, stats.encode());
    store
        .during(
            Pause::Read(Column::Meta),
            || cs.utxo_stats(),
            || cs.commit_batch(changed).unwrap(),
        )
        .unwrap();
    assert_eq!(cs.utxo_stats().unwrap(), Some(stats));
    let pools = ValuePools {
        sapling: 2,
        sprout: 1,
    };
    let mut changed = WriteBatch::new();
    changed.put(Column::Meta, VALUE_POOLS_KEY, pools.encode());
    store
        .during(
            Pause::Read(Column::Meta),
            || cs.value_pools(),
            || cs.commit_batch(changed).unwrap(),
        )
        .unwrap();
    assert_eq!(cs.value_pools().unwrap(), Some(pools));
}

#[test]
fn reads_inside_publication_bypass_old_hits_and_never_fill() {
    let (_dir, cs) = test_state(TestStore::default());
    let mut seed = WriteBatch::new();
    cs.utxos.put(&mut seed, &outpoint(), &coin(7));
    cs.commit_batch(seed).unwrap();
    let mut changed = WriteBatch::new();
    cs.utxos.put(&mut changed, &outpoint(), &coin(8));
    cs.store_unconnected_block_bytes(&mut changed, &[0x55; 32], b"pending");
    cs.store()
        .during(
            Pause::Written,
            || cs.commit_batch(changed),
            || {
                assert_eq!(cs.utxo_entry(&outpoint()).unwrap(), Some(coin(8)));
                assert!(cs.has_unconnected_block(&[0x55; 32]).unwrap());
                let key = outpoint_key_bytes(&outpoint());
                assert_eq!(
                    cs.utxo_cache.lock().unwrap().get(&key),
                    Some(coin(7).encode().as_slice())
                );
            },
        )
        .unwrap();
    assert_eq!(cs.utxo_entry(&outpoint()).unwrap(), Some(coin(8)));
    assert_eq!(cs.generation() & 1, 0);
}

#[test]
fn rebuilds_cannot_overwrite_a_concurrent_commit() {
    let (_dir, cs) = test_state(TestStore::default());
    let stats = UtxoStats {
        txouts: 1,
        total_amount: 17,
    };
    let mut changed = WriteBatch::new();
    cs.utxos.put(&mut changed, &outpoint(), &coin(17));
    changed.put(Column::Meta, UTXO_STATS_KEY, stats.encode());
    let result = cs.store().during(
        Pause::Snapshot,
        || cs.ensure_utxo_stats(),
        || cs.commit_batch(changed).unwrap(),
    );
    assert_eq!(result.unwrap(), stats);
    assert_eq!(
        cs.store().get(Column::Meta, UTXO_STATS_KEY).unwrap(),
        Some(stats.encode())
    );

    let pools = ValuePools {
        sapling: 3,
        sprout: 4,
    };
    let mut changed = WriteBatch::new();
    changed.put(Column::Meta, VALUE_POOLS_KEY, pools.encode());
    assert_eq!(cs.value_pools().unwrap(), None);
    let result = cs.store().during(
        Pause::Snapshot,
        || cs.ensure_value_pools(),
        || cs.commit_batch(changed).unwrap(),
    );
    assert_eq!(result.unwrap(), pools);
    assert_eq!(
        cs.store().get(Column::Meta, VALUE_POOLS_KEY).unwrap(),
        Some(pools.encode())
    );
}

#[test]
fn failed_writes_and_uncommitted_header_flags_never_escape() {
    let (_dir, cs) = test_state(TestStore::default());
    let hash = [3; 32];
    let mut seed = WriteBatch::new();
    cs.index.put_header(&mut seed, &hash, &header(5));
    cs.utxos.put(&mut seed, &outpoint(), &coin(10));
    let key = outpoint_key_bytes(&outpoint());
    seed.put(Column::Fluxnode, key.as_bytes(), record(6).encode());
    cs.commit_batch(seed).unwrap();
    assert_eq!(
        cs.payments_cache().unwrap().records_by_outpoint[&key],
        record(6)
    );

    let mut changed = WriteBatch::new();
    cs.mark_header_failed(&mut changed, &hash).unwrap();
    assert!(!cs.header_entry(&hash).unwrap().unwrap().is_failed());
    cs.utxos.delete(&mut changed, &outpoint());
    changed.put(Column::Fluxnode, key.as_bytes(), record(7).encode());

    for (fault, written) in [(Fault::BeforeWrite, false), (Fault::AfterWrite, true)] {
        *cs.store().fault.lock().unwrap() = Some(fault);
        assert!(cs
            .commit_batch(changed.clone())
            .unwrap_err()
            .failure_class()
            .is_local());
        assert_eq!(cs.generation() & 1, 0);
        assert_eq!(
            cs.header_entry(&hash).unwrap().unwrap().is_failed(),
            written
        );
        assert_eq!(cs.utxo_entry(&outpoint()).unwrap().is_none(), written);
        assert_eq!(
            cs.payments_cache().unwrap().records_by_outpoint[&key],
            record(if written { 7 } else { 6 })
        );
    }
    cs.commit_batch(changed).unwrap();
}

#[test]
fn failed_commit_fences_outstanding_fills_even_if_the_backend_applied_it() {
    let (_dir, cs) = test_state(TestStore::default());
    let key = outpoint_key_bytes(&outpoint());
    cs.store()
        .put(Column::Utxo, key.as_bytes(), &coin(3).encode())
        .unwrap();
    let mut batch = WriteBatch::new();
    cs.utxos.delete(&mut batch, &outpoint());
    *cs.store().fault.lock().unwrap() = Some(Fault::AfterWrite);
    cs.store()
        .during(
            Pause::Read(Column::Utxo),
            || cs.utxo_entry(&outpoint()),
            || assert!(cs.commit_batch(batch).is_err()),
        )
        .unwrap();
    assert!(cs
        .utxo_entry_for_spend(key, &mut UtxoCacheStats::default())
        .unwrap()
        .is_none());
}

#[test]
fn poisoned_consensus_lock_stops_commit_before_storage() {
    let (_dir, cs) = test_state(TestStore::default());
    let key = outpoint_key_bytes(&outpoint());
    assert!(cs.payments_cache().unwrap().records_by_outpoint.is_empty());
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let _guard = cs.utxo_cache.lock().unwrap();
        panic!("injected cache panic");
    }));
    let mut batch = WriteBatch::new();
    batch.put(Column::Fluxnode, key.as_bytes(), record(4).encode());
    assert!(catch_unwind(AssertUnwindSafe(|| cs.commit_batch(batch))).is_err());
    assert!(cs.fluxnode_record(&outpoint()).unwrap().is_none());
    assert!(catch_unwind(AssertUnwindSafe(|| cs.utxo_entry(&outpoint()))).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| cs.commit_batch(WriteBatch::new()))).is_err());
}

#[test]
fn failed_payment_load_retries_and_malformed_updates_never_reach_storage() {
    let (_dir, cs) = test_state(TestStore::default());
    let key = outpoint_key_bytes(&outpoint());
    let mut seed = WriteBatch::new();
    seed.put(Column::Fluxnode, key.as_bytes(), record(1).encode());
    cs.commit_batch(seed).unwrap();
    *cs.store().fault.lock().unwrap() = Some(Fault::Scan);
    assert!(cs.payments_cache().is_err());
    assert!(!cs.fluxnode_payments.lock().unwrap().initialized);
    assert_eq!(
        cs.payments_cache().unwrap().records_by_outpoint[&key],
        record(1)
    );

    for (column, name) in [
        (Column::Fluxnode, key.as_bytes()),
        (Column::Meta, UTXO_STATS_KEY),
        (Column::Meta, VALUE_POOLS_KEY),
        (Column::Meta, SPROUT_TREE_KEY),
        (Column::Meta, SAPLING_TREE_KEY),
    ] {
        let mut batch = WriteBatch::new();
        cs.utxos.put(&mut batch, &outpoint(), &coin(99));
        batch.put(column, name, [0xff]);
        assert!(cs
            .commit_batch(batch)
            .unwrap_err()
            .failure_class()
            .is_local());
        assert!(!cs.utxo_exists(&outpoint()).unwrap());
        assert_eq!(cs.fluxnode_record(&outpoint()).unwrap(), Some(record(1)));
    }
}

#[test]
fn same_batch_order_and_overlay_coalescing_are_preserved() {
    let (_dir, cs) = test_state(WriteOverlayStore::new(MemoryStore::new()));
    cs.store().enable_buffering().unwrap();
    let hash = [3; 32];
    let key = outpoint_key_bytes(&outpoint());
    assert!(cs.payments_cache().unwrap().records_by_outpoint.is_empty());
    let mut batch = WriteBatch::new();
    cs.index.put_header(&mut batch, &hash, &header(1));
    cs.index.delete_header(&mut batch, &hash);
    batch.put(Column::FluxnodeKey, hash, [5; 32]);
    batch.delete(Column::FluxnodeKey, hash);
    batch.put(Column::Fluxnode, key.as_bytes(), record(3).encode());
    batch.delete(Column::Fluxnode, key.as_bytes());
    batch.put(Column::Fluxnode, key.as_bytes(), record(5).encode());
    cs.utxos.put(&mut batch, &outpoint(), &coin(1));
    cs.commit_batch(batch).unwrap();
    let mut batch = WriteBatch::new();
    cs.utxos.delete(&mut batch, &outpoint());
    cs.utxos.put(&mut batch, &outpoint(), &coin(5));
    cs.commit_batch(batch).unwrap();
    assert!(cs.header_entry(&hash).unwrap().is_none());
    assert!(cs.fluxnode_key(KeyId(hash)).unwrap().is_none());
    assert_eq!(
        cs.payments_cache().unwrap().records_by_outpoint[&key],
        record(5)
    );
    assert_eq!(cs.utxo_set_info().unwrap().total_amount, 5);
    assert_eq!(cs.store().metrics().flush_count, 0);
    assert_eq!(
        cs.store()
            .inner()
            .get(Column::Utxo, key.as_bytes())
            .unwrap(),
        None
    );
    let flush = cs.store().disable_and_flush().unwrap();
    assert_eq!(
        (flush.absorbed_ops, flush.flushed_ops, flush.coalesced_ops),
        (10, 4, 6)
    );
    assert_eq!(cs.utxo_set_info().unwrap().total_amount, 5);
}

#[test]
fn one_snapshot_pins_both_hashes_tip_totals_and_pools_across_a_commit() {
    let (_dir, cs) = test_state(TestStore::default());
    let hash = [0x10; 32];
    let mut seed = WriteBatch::new();
    cs.index.put_header(&mut seed, &hash, &header(8));
    cs.index.set_best_block(&mut seed, &hash);
    let pools = ValuePools {
        sprout: 2,
        sapling: 3,
    };
    seed.put(Column::Meta, VALUE_POOLS_KEY, pools.encode());
    cs.utxos.put(&mut seed, &outpoint(), &coin(17));
    let other = OutPoint {
        index: 256,
        ..outpoint()
    };
    cs.utxos.put(
        &mut seed,
        &other,
        &UtxoEntry {
            height: 4,
            tx_version: None,
            is_coinbase: false,
            ..coin(11)
        },
    );
    cs.commit_batch(seed).unwrap();

    let mut disconnect = WriteBatch::new();
    cs.index
        .put_header(&mut disconnect, &[0x11; 32], &header(7));
    cs.index.set_best_block(&mut disconnect, &[0x11; 32]);
    cs.utxos.delete(&mut disconnect, &other);
    disconnect.put(
        Column::Meta,
        VALUE_POOLS_KEY,
        ValuePools::default().encode(),
    );
    let info = cs
        .store()
        .during(
            Pause::Snapshot,
            || cs.utxo_set_info(),
            || cs.commit_batch(disconnect).unwrap(),
        )
        .unwrap();
    assert_eq!(
        (info.height, info.best_block, info.value_pools),
        (8, hash, pools)
    );
    assert_eq!(
        (info.transactions, info.txouts, info.total_amount),
        (1, 2, 28)
    );
    // Independent byte vectors: vout 256 sorts before 1 by stored key, after
    // 1 by numeric index in the legacy serialization.
    assert_eq!(
        info.hash_serialized.as_slice(),
        hex_to_bytes("58cafee847abd8ec6fc004240dbbb98258ace08f5975e5c4c2aec431cf80dc17").unwrap()
    );
    assert_eq!(
        info.utxo_commitment_v1.as_slice(),
        hex_to_bytes("83078abdff860adb73c67ceabdd6c2a9045d9bbed9ad61b65be04418ab0397d8").unwrap()
    );

    let after = cs.utxo_set_info().unwrap();
    assert_eq!(
        (after.height, after.best_block, after.value_pools),
        (7, [0x11; 32], ValuePools::default())
    );
    assert_eq!(after.total_amount, 17);
    assert_ne!(info.utxo_commitment_v1, after.utxo_commitment_v1);
}

#[test]
fn full_commitment_detects_changes_omitted_from_the_legacy_hash() {
    let (_dir, cs) = test_state(TestStore::default());
    let mut seed = WriteBatch::new();
    cs.utxos.put(&mut seed, &outpoint(), &coin(17));
    cs.commit_batch(seed).unwrap();
    let before = cs.utxo_set_info().unwrap();
    for (hash, height, is_coinbase) in [(0x21, 2, true), (0x20, 3, true), (0x20, 2, false)] {
        let mut changed = WriteBatch::new();
        cs.utxos.delete(&mut changed, &outpoint());
        let key = OutPoint {
            hash: [hash; 32],
            ..outpoint()
        };
        cs.utxos.put(
            &mut changed,
            &key,
            &UtxoEntry {
                height,
                tx_version: None,
                is_coinbase,
                ..coin(17)
            },
        );
        cs.commit_batch(changed).unwrap();
        let after = cs.utxo_set_info().unwrap();
        assert_eq!(before.hash_serialized, after.hash_serialized);
        assert_ne!(before.utxo_commitment_v1, after.utxo_commitment_v1);
        let mut restore = WriteBatch::new();
        cs.utxos.delete(&mut restore, &key);
        cs.utxos.put(&mut restore, &outpoint(), &coin(17));
        cs.commit_batch(restore).unwrap();
    }
}

#[test]
fn malformed_snapshot_data_cannot_produce_a_commitment() {
    let (_dir, cs) = test_state(TestStore::default());
    let key = outpoint_key_bytes(&outpoint());
    let mut bytes = coin(11).encode();
    *bytes.last_mut().unwrap() = 2;
    cs.store()
        .put(Column::Utxo, key.as_bytes(), &bytes)
        .unwrap();
    assert!(cs.utxo_set_info().is_err());
    cs.store().delete(Column::Utxo, key.as_bytes()).unwrap();

    cs.store()
        .put(Column::Meta, b"best_block", &[8; 32])
        .unwrap();
    assert!(matches!(
        cs.utxo_set_info(),
        Err(ChainStateError::MissingHeader)
    ));
    cs.store().delete(Column::Meta, b"best_block").unwrap();
    cs.store()
        .put(Column::Meta, VALUE_POOLS_KEY, &[0xff])
        .unwrap();
    assert!(cs.utxo_set_info().is_err());
}

#[test]
fn unrelated_header_publication_during_a_cold_scan_is_retriable() {
    let (_dir, cs) = test_state(TestStore::default());
    let write = || {
        let mut batch = WriteBatch::new();
        batch.put(Column::Meta, b"unrelated_header_update", b"ok");
        cs.commit_batch(batch).unwrap();
    };
    let stats = cs
        .store()
        .during(Pause::Snapshot, || cs.ensure_utxo_stats(), write);
    assert_eq!(stats.unwrap(), UtxoStats::default());
    let pools = cs
        .store()
        .during(Pause::Snapshot, || cs.ensure_value_pools(), write);
    assert_eq!(pools.unwrap(), ValuePools::default());
    let initialized = cs.store().during(
        Pause::Scanned(Column::Fluxnode),
        || cs.payments_cache().unwrap().initialized,
        write,
    );
    assert!(initialized);
    let _ = cs
        .store()
        .during(Pause::Read(Column::Meta), || cs.sapling_root(), write)
        .unwrap();
}

#[test]
fn concurrent_publications_cannot_starve_cold_loads_or_aggregate_rebuilds() {
    use std::cell::Cell;
    let (_dir, cs) = test_state(TestStore::default());
    let scans = Cell::new(0);
    let scan = || {
        scans.set(scans.get() + 1);
        if scans.get() <= 2 {
            // An unrelated write lands during every optimistic load.
            assert!(cs.commit_lock.try_lock().is_ok());
            let mut batch = WriteBatch::new();
            batch.put(Column::Meta, b"new_header", b"1");
            cs.commit_batch(batch).unwrap();
        } else {
            assert_eq!(scans.get(), 3);
            assert!(matches!(
                cs.commit_lock.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
        }
        Ok(scans.get())
    };
    let cache = Mutex::new(0u32);
    assert_eq!(
        *cs.fill_derived_cache(&cache, |v| *v != 0, scan).unwrap(),
        3
    );
    assert_eq!(
        *cs.fill_derived_cache(&cache, |v| *v != 0, scan).unwrap(),
        3
    );
    scans.set(0);
    let current = cs
        .ensure_aggregate(
            b"rebuild_test",
            || Ok(None),
            scan,
            |n| n.to_le_bytes().to_vec(),
        )
        .unwrap();
    assert_eq!(current, 3);
    assert_eq!(
        cs.store().get(Column::Meta, b"rebuild_test").unwrap(),
        Some(3u32.to_le_bytes().to_vec())
    );
}

#[test]
fn sparse_undo_rollover_visits_live_pointers_instead_of_two_million_heights() {
    let (_dir, cs) = test_state(TestStore::default());
    let first = cs.undo.append(&[1u8; 100]).unwrap();
    let second = cs.undo.append(&vec![2u8; 999_950]).unwrap();
    assert_eq!(first.file_id, 0);
    assert_eq!(second.file_id, 1);
    let mut batch = WriteBatch::new();
    let info = FlatFileInfo {
        blocks: 2,
        height_first: 0,
        height_last: 2_061_294,
        ..Default::default()
    };
    batch.put(Column::Meta, undo_file_info_key(0).to_vec(), info.encode());
    batch.put(
        Column::Meta,
        META_UNDO_FILES_LAST_FILE_KEY,
        1u32.to_le_bytes().to_vec(),
    );
    for (hash, loc) in [([1; 32], first), ([2; 32], second)] {
        batch.put(Column::BlockUndo, hash, loc.encode());
        let entry = BlockIndexEntry {
            block: first,
            undo: Some(loc),
            tx_count: 1,
            status: STATUS_HAVE_UNDO | STATUS_HAVE_DATA,
        };
        batch.put(Column::BlockIndex, hash, entry.encode());
    }
    batch.put(Column::BlockUndo, [3; 32], vec![3; 64]);
    cs.commit_batch(batch).unwrap();
    cs.prune_flatfiles_kind(FlatFileKind::Undo, 2_061_293)
        .unwrap();
    assert!(cs.has_block_undo(&[1; 32]).unwrap());
    *cs.store().fault.lock().unwrap() = Some(Fault::Scan);
    assert!(cs
        .prune_flatfiles_kind(FlatFileKind::Undo, 2_061_294)
        .is_err());
    assert!(cs.has_block_undo(&[1; 32]).unwrap());
    assert!(cs
        .meta_u32_le(META_UNDO_FILES_PRUNED_FILE_KEY)
        .unwrap()
        .is_none());
    cs.prune_flatfiles_kind(FlatFileKind::Undo, 2_061_294)
        .unwrap();
    assert_eq!(
        cs.store()
            .height_reads
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        cs.meta_u32_le(META_UNDO_FILES_PRUNED_FILE_KEY).unwrap(),
        Some(1)
    );
    assert_eq!(cs.undo.file_len(0).unwrap(), None);
    assert!(!cs.has_block_undo(&[1; 32]).unwrap());
    let retired = cs.block_index_entry(&[1; 32]).unwrap().unwrap();
    assert!(retired.undo.is_none());
    assert_eq!(retired.status, STATUS_HAVE_DATA);
    assert!(cs.has_block_undo(&[2; 32]).unwrap());
    assert!(cs.has_block_undo(&[3; 32]).unwrap());
    assert_eq!(
        cs.block_index_entry(&[2; 32]).unwrap().unwrap().undo,
        Some(second)
    );
}

#[test]
fn utxo_commitment_matches_cpp_coins_vector() {
    // The independent LevelDB decoder in scripts/test_cpp_utxo_commitment.py
    // sees one compressed CCoins row with vouts 0, 1 and 256.
    let (_dir, cs) = test_state(MemoryStore::new());
    let hash = std::array::from_fn(|i| i as u8);
    let mut batch = WriteBatch::new();
    cs.index.put_header(&mut batch, &hash, &header(42));
    cs.index.set_best_block(&mut batch, &hash);
    batch.put(
        Column::Meta,
        VALUE_POOLS_KEY,
        ValuePools::default().encode(),
    );
    let mut p2sh = vec![0xa9, 0x14];
    p2sh.extend_from_slice(&[0x33; 20]);
    p2sh.push(0x87);
    for (index, value, script_pubkey) in
        [(0, 1, vec![0x51]), (1, 0, vec![]), (256, 100_000_000, p2sh)]
    {
        cs.utxos.put(
            &mut batch,
            &OutPoint {
                hash: [0x11; 32],
                index,
            },
            &UtxoEntry {
                height: 7,
                value,
                script_pubkey,
                is_coinbase: true,
                tx_version: Some(1),
            },
        );
    }
    cs.commit_batch(batch).unwrap();
    let info = cs.utxo_set_info().unwrap();
    assert_eq!(
        (info.transactions, info.txouts, info.total_amount),
        (1, 3, 100_000_001)
    );
    assert_eq!(
        info.utxo_commitment_v1.as_slice(),
        hex_to_bytes("aef2605559ee5ad7da001b5cc206a744d299919fe291215d6abbeef42eaf99d7").unwrap()
    );
}

fn probe_txs(outputs: usize, inputs: u32) -> [Transaction; 2] {
    let mut vout = vec![
        TxOut {
            value: 1,
            script_pubkey: vec![0x51]
        };
        outputs
    ];
    vout.push(TxOut {
        value: 0,
        script_pubkey: vec![0x6a],
    });
    let vin = (1..=inputs)
        .map(|index| TxIn {
            prevout: OutPoint {
                index,
                ..outpoint()
            },
            script_sig: Vec::new(),
            sequence: u32::MAX,
        })
        .collect();
    [make_tx(vec![], vout), make_tx(vin, vec![])]
}

#[test]
fn bip30_precedes_spend_decode_errors_and_observes_overlay_deletions() {
    let (_dir, cs) = test_state(WriteOverlayStore::new(MemoryStore::new()));
    let ids = [[1; 32], [2; 32]];
    let candidate = |index| {
        outpoint_key_bytes(&OutPoint {
            hash: ids[0],
            index,
        })
    };
    let input = outpoint_key_bytes(&outpoint());
    let store = cs.store();
    store
        .put(Column::Utxo, candidate(15).as_bytes(), &coin(1).encode())
        .unwrap();
    store.enable_buffering().unwrap();
    // The OP_RETURN at index 16 is exempt. Neither output is in the LRU.
    store
        .put(Column::Utxo, candidate(16).as_bytes(), &coin(2).encode())
        .unwrap();
    store.put(Column::Utxo, input.as_bytes(), &[0xff]).unwrap();
    let txs = probe_txs(16, 8);
    let probe = || cs.prefetch_utxos(&txs, &ids, 8, &mut UtxoCacheStats::default());
    assert!(matches!(
        probe(),
        Err(ChainStateError::Validation(ValidationError::InvalidBlock(
            "bad-txns-BIP30"
        )))
    ));
    store
        .delete(Column::Utxo, candidate(15).as_bytes())
        .unwrap();
    assert!(matches!(probe(), Err(ChainStateError::Store(_))));
    store
        .put(Column::Utxo, input.as_bytes(), &coin(7).encode())
        .unwrap();
    assert_eq!(probe().unwrap().spends[&input], Some(coin(7)));
    store
        .put(Column::Utxo, candidate(15).as_bytes(), &coin(3).encode())
        .unwrap();
    assert!(matches!(
        probe(),
        Err(ChainStateError::Validation(ValidationError::InvalidBlock(
            "bad-txns-BIP30"
        )))
    ));
}

#[test]
fn prefetch_reprobes_spends_after_publication_during_bip30() {
    // One bad hit plus eight cold spends also exercises the parallel join.
    for (outputs, inputs) in [(1, 1), (16, 9)] {
        let (_dir, cs) = test_state(TestStore::default());
        let txs = probe_txs(outputs, inputs);
        let ids = [[1; 32], [2; 32]];
        let mut seed = WriteBatch::new();
        // A stale decode error must not survive the publication either.
        seed.put(
            Column::Utxo,
            outpoint_key_bytes(&outpoint()).as_bytes(),
            [0xff],
        );
        cs.commit_batch(seed).unwrap();
        let mut update = WriteBatch::new();
        cs.utxos.put(&mut update, &outpoint(), &coin(4));
        let reads = cs
            .store()
            .during(
                Pause::Read(Column::Utxo),
                || cs.prefetch_utxos(&txs, &ids, inputs as usize, &mut UtxoCacheStats::default()),
                || cs.commit_batch(update).unwrap(),
            )
            .unwrap();
        assert_eq!(
            reads.spends[&outpoint_key_bytes(&outpoint())],
            Some(coin(4))
        );
    }
}

#[test]
fn generation_is_checked_after_parallel_spend_reads_finish() {
    let (_dir, cs) = test_state(TestStore::default());
    let txs = probe_txs(16, 8);
    let ids = [[1; 32], [2; 32]];
    let key = outpoint_key_bytes(&outpoint());
    cs.store()
        .put(Column::Utxo, key.as_bytes(), &coin(3).encode())
        .unwrap();
    let mut update = WriteBatch::new();
    cs.utxos.put(&mut update, &outpoint(), &coin(4));
    // A single Rayon worker finishes the left-hand BIP30 checks before
    // the cold spend read pauses on the old value in the right-hand job.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let reads = cs
        .store()
        .during(
            Pause::SpendRead,
            || pool.install(|| cs.prefetch_utxos(&txs, &ids, 8, &mut UtxoCacheStats::default())),
            || {
                assert!(cs.store().utxo_reads.load(AtomicOrdering::Relaxed) > 16);
                cs.commit_batch(update).unwrap();
            },
        )
        .unwrap();
    assert_eq!(reads.spends[&key], Some(coin(4)));
}

#[test]
fn collateral_reuses_a_spend_only_after_local_checks_and_in_the_same_generation() {
    let (_dir, cs) = test_state(TestStore::default());
    let store = cs.store();
    let key = outpoint_key_bytes(&outpoint());
    store
        .put(Column::Utxo, key.as_bytes(), &coin(7).encode())
        .unwrap();
    let mut txs = probe_txs(0, 1);
    txs[1].vin.push(txs[1].vin[0].clone());
    let ids = [[1; 32], [2; 32]];
    let mut stats = UtxoCacheStats::default();
    let reads = cs.prefetch_utxos(&txs, &ids, 2, &mut stats).unwrap();
    assert_eq!((stats.hits, stats.misses), (0, 1));
    let mut created = HashMap::new();
    let mut spent = HashSet::new();
    let lookup = |created: &HashMap<_, _>, spent: &HashSet<_>| {
        cs.lookup_fluxnode_collateral(&outpoint(), created, spent, Some(&reads))
    };
    assert_eq!(lookup(&created, &spent).unwrap(), coin(7));
    assert_eq!(reads.spends[&key], Some(coin(7)));
    assert_eq!(store.utxo_reads.load(AtomicOrdering::Relaxed), 1);
    assert!(cs.utxo_cache.lock().unwrap().get(&key).is_none());
    created.insert(
        key,
        CreatedUtxo {
            outpoint: outpoint(),
            entry: coin(9),
            address_key: None,
        },
    );
    assert_eq!(lookup(&created, &spent).unwrap(), coin(9));
    spent.insert(key);
    assert!(matches!(
        lookup(&created, &spent),
        Err(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode collateral spent in block"
        )))
    ));
    let mut deletion = WriteBatch::new();
    cs.utxos.delete(&mut deletion, &outpoint());
    cs.commit_batch(deletion).unwrap();
    assert!(matches!(
        lookup(&HashMap::new(), &HashSet::new()),
        Err(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode collateral not found"
        )))
    ));
    let missing = cs.prefetch_utxos(&txs, &ids, 2, &mut stats).unwrap();
    assert!(missing.spends[&key].is_none());
    let mut replacement = WriteBatch::new();
    cs.utxos.put(&mut replacement, &outpoint(), &coin(11));
    cs.commit_batch(replacement).unwrap();
    assert_eq!(
        cs.collateral_utxo(key, Some(&missing)).unwrap(),
        Some(coin(11))
    );
}

#[test]
fn connect_record_uses_only_published_positive_payments_and_preserves_raw_ip() {
    let (_dir, cs) = test_state(TestStore::default());
    let store = cs.store();
    let key = outpoint_key_bytes(&outpoint());
    let read = || cs.connect_fluxnode_record(&outpoint()).unwrap();
    let mut old = record(1);
    old.set_ip_bytes(b"1.2.\xff");
    store
        .put(Column::Fluxnode, key.as_bytes(), &old.encode())
        .unwrap();
    assert_eq!(read(), Some(old.clone()));
    assert!(!cs.fluxnode_payments.lock().unwrap().initialized);
    drop(cs.payments_cache().unwrap());
    assert_eq!(read(), Some(old));
    assert_eq!(store.record_reads.load(AtomicOrdering::Relaxed), 1);
    let mut update = WriteBatch::new();
    update.put(Column::Fluxnode, key.as_bytes(), record(2).encode());
    store
        .during(
            Pause::Written,
            || cs.commit_batch(update),
            || assert_eq!(read(), Some(record(2))),
        )
        .unwrap();
    assert_eq!(read(), Some(record(2)));
    assert_eq!(store.record_reads.load(AtomicOrdering::Relaxed), 2);
    let mut deletion = WriteBatch::new();
    deletion.delete(Column::Fluxnode, key.as_bytes());
    cs.commit_batch(deletion).unwrap();
    assert!(read().is_none());
    assert_eq!(store.record_reads.load(AtomicOrdering::Relaxed), 3);
}

#[test]
fn confirm_reuses_only_the_matching_record_and_obeys_durability() {
    let store = WriteOverlayStore::new(TestStore::default());
    let key = outpoint_key_bytes(&outpoint());
    let previous = record(2);
    store
        .put(Column::Fluxnode, key.as_bytes(), &previous.encode())
        .unwrap();
    let mut tx = make_tx(vec![], vec![]);
    tx.version = fluxd_primitives::transaction::FLUXNODE_TX_VERSION;
    tx.fluxnode = Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(FluxnodeConfirmTx {
        collateral: outpoint(),
        sig_time: 10,
        benchmark_tier: 1,
        benchmark_sig_time: 11,
        update_type: 1,
        ip: "192.0.2.1".into(),
        ip_raw: None,
        sig: vec![],
        benchmark_sig: vec![],
    })));
    let apply = |candidate: Option<&FluxnodeRecord>| {
        let mut batch = WriteBatch::new();
        let result =
            apply_fluxnode_tx_with_validated_confirm(&store, &mut batch, &tx, 100, None, candidate);
        if let Ok(Some(updated)) = &result {
            assert!(matches!(batch.iter().next(), Some(WriteOp::Put {
                column: Column::Fluxnode, key: k, value,
            }) if k.as_slice() == key.as_bytes() && value.as_slice() == updated.encode()));
            assert_eq!(batch.len(), 1);
        } else {
            assert!(batch.is_empty());
        }
        result
    };
    let reads = || store.inner().record_reads.load(AtomicOrdering::Relaxed);
    let applied = apply(Some(&previous)).unwrap().unwrap();
    assert_eq!(reads(), 0);
    assert_eq!(applied.last_confirmed_height, 100);
    assert_eq!(applied.last_paid_height, 2);
    assert_eq!(apply(None).unwrap().as_ref(), Some(&applied));
    let mut other = record(9);
    other.collateral.index += 1;
    assert_eq!(apply(Some(&other)).unwrap().as_ref(), Some(&applied));
    assert_eq!(reads(), 2);
    store.delete(Column::Fluxnode, key.as_bytes()).unwrap();
    assert!(apply(Some(&other)).unwrap().is_none());
    store
        .put(Column::Fluxnode, key.as_bytes(), &[0xff])
        .unwrap();
    assert!(apply(Some(&other)).is_err());
    assert_eq!(reads(), 4);
    store
        .put(Column::Fluxnode, key.as_bytes(), &previous.encode())
        .unwrap();
    store.durability().fail("test failure");
    assert!(apply(Some(&previous))
        .unwrap_err()
        .to_string()
        .contains("test failure"));
    assert_eq!(reads(), 4);
}

#[test]
fn durability_failure_fences_warm_connect_reads() {
    let (_dir, cs) = test_state(WriteOverlayStore::new(MemoryStore::new()));
    let key = outpoint_key_bytes(&outpoint());
    let mut seed = WriteBatch::new();
    seed.put(Column::Fluxnode, key.as_bytes(), record(1).encode());
    cs.utxos.put(&mut seed, &outpoint(), &coin(7));
    cs.commit_batch(seed).unwrap();
    drop(cs.payments_cache().unwrap());
    let reads = cs
        .prefetch_utxos(
            &probe_txs(1, 1),
            &[[1; 32], [2; 32]],
            1,
            &mut UtxoCacheStats::default(),
        )
        .unwrap();
    cs.store().durability().fail("test failure");
    assert!(matches!(
        cs.collateral_utxo(key, Some(&reads)),
        Err(ChainStateError::Store(_))
    ));
    assert!(matches!(
        cs.connect_fluxnode_record(&outpoint()),
        Err(ChainStateError::Store(_))
    ));
}
