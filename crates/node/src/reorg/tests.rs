use super::*;
use crate::mempool::{build_mempool_entry, MempoolErrorKind, ValidatedEntry};
use crate::tests::{build_coinbase_tx, connect_regtest_block, merkle_root};
use crate::{
    chain_params, ensure_genesis, BlockHeader, ChainStateOptions, FlatFileStore, MemoryStore,
    Network, OutPoint, Transaction, TxIn, TxOut, CURRENT_VERSION,
};
use fluxd_storage::{Column, PrefixVisitor, ReadSnapshot, ScanResult, StoreError};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{oneshot, watch};

// Model a write that becomes visible before an I/O or pruning error.
struct TestStore {
    inner: MemoryStore,
    fail_after: Mutex<Option<usize>>,
    halted: AtomicBool,
    reads: AtomicUsize,
    check_selection_lock: Mutex<Option<Arc<Mutex<()>>>>,
    pause: Mutex<
        Option<(
            oneshot::Sender<std::thread::ThreadId>,
            oneshot::Receiver<()>,
        )>,
    >,
}

impl crate::IbdBatchControl for TestStore {}

impl KeyValueStore for TestStore {
    fn check_health(&self) -> Result<(), StoreError> {
        if self.halted.load(Ordering::Relaxed) {
            return Err(StoreError::Backend("injected storage halt".into()));
        }
        Ok(())
    }
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.check_health()?;
        if column == Column::Meta && key == b"best_header" {
            if let Some(writer) = self.check_selection_lock.lock().unwrap().take() {
                assert!(matches!(
                    writer.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
            }
        }
        self.inner.get(column, key)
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
        self.inner.for_each_prefix(column, prefix, visitor)
    }
    fn snapshot(&self) -> Box<dyn ReadSnapshot> {
        self.inner.snapshot()
    }
    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        self.inner.write_batch(batch)?;
        if let Some((started, resume)) = self.pause.lock().unwrap().take() {
            started.send(std::thread::current().id()).unwrap();
            let _ = resume.blocking_recv();
        }
        let mut countdown = self.fail_after.lock().unwrap();
        if let Some(left) = countdown.as_mut() {
            *left -= 1;
            if *left == 0 {
                countdown.take();
                return Err(StoreError::Backend("injected after commit".into()));
            }
        }
        Ok(())
    }
}

struct Fixture {
    cs: Arc<ChainState<TestStore>>,
    store: Arc<TestStore>,
    params: Arc<ChainParams>,
    flags: ValidationFlags,
    policy: MempoolPolicy,
    pool: Arc<Mutex<Mempool>>,
    fees: Arc<Mutex<FeeEstimator>>,
    writer: Arc<Mutex<()>>,
    funding: Hash256,
    fork: Hash256,
    _dir: tempfile::TempDir,
}

fn spend(hash: Hash256, index: u32, value: i64) -> Transaction {
    Transaction {
        f_overwintered: false,
        version: 1,
        version_group_id: 0,
        vin: vec![TxIn {
            prevout: OutPoint { hash, index },
            script_sig: Vec::new(),
            sequence: u32::MAX,
        }],
        vout: vec![TxOut {
            value,
            script_pubkey: vec![0x51],
        }],
        lock_time: 0,
        expiry_height: 0,
        value_balance: 0,
        shielded_spends: Vec::new(),
        shielded_outputs: Vec::new(),
        join_splits: Vec::new(),
        join_split_pub_key: [0; 32],
        join_split_sig: [0; 64],
        binding_sig: [0; 64],
        fluxnode: None,
    }
}

fn id(tx: &Transaction) -> Hash256 {
    tx.txid().unwrap()
}

fn child(parent: &Transaction) -> Transaction {
    spend(id(parent), 0, parent.vout[0].value - 1_000)
}

fn coinbase(params: &ChainParams, height: i32, branch: u8) -> Transaction {
    let mut tx = build_coinbase_tx(height, params, vec![0x51]);
    let script = &mut tx.vin[0].script_sig;
    script.clear();
    crate::push_data(script, &crate::script_num_to_vec(i64::from(height)));
    script.push(branch);
    tx
}

impl Fixture {
    fn new() -> Self {
        Self::with_storage(ChainStateOptions::standard(), 16_000_000)
    }

    fn with_storage(options: ChainStateOptions, file_size: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(TestStore {
            inner: MemoryStore::new(),
            fail_after: Mutex::new(None),
            halted: AtomicBool::new(false),
            reads: AtomicUsize::new(0),
            check_selection_lock: Mutex::new(None),
            pause: Mutex::new(None),
        });
        let cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            store.clone(),
            FlatFileStore::new(dir.path(), file_size).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", file_size).unwrap(),
            1024,
            options,
        ));
        let params = Arc::new(chain_params(Network::Regtest));
        let flags = ValidationFlags {
            check_script: true,
            ..Default::default()
        };
        let writer = Arc::new(Mutex::new(()));
        ensure_genesis(&cs, &params, &flags, None, &writer).unwrap();
        let mut cb = coinbase(&params, 1, 0);
        cb.vout = vec![
            TxOut {
                value: 100_000,
                script_pubkey: vec![0x51]
            };
            10
        ];
        let funding = id(&cb);
        connect_regtest_block(&cs, &params, 1, vec![cb]);
        for height in 2..=100 {
            connect_regtest_block(&cs, &params, height, vec![coinbase(&params, height, 0)]);
        }
        let fork = cs.best_block().unwrap().unwrap().hash;
        let mut policy = MempoolPolicy::standard(1_000, false);
        policy.limit_free_relay_kb_per_minute = 0;
        Self {
            cs,
            store,
            params,
            flags,
            policy,
            pool: Arc::new(Mutex::new(Mempool::new(1_000_000))),
            fees: Arc::new(Mutex::new(FeeEstimator::new(1_000))),
            writer,
            funding,
            fork,
            _dir: dir,
        }
    }

    fn activation(&self) -> Activation<'_, TestStore> {
        Activation {
            chainstate: &self.cs,
            write_lock: &self.writer,
            mempool: &self.pool,
            fee_estimator: &self.fees,
            params: &self.params,
            flags: &self.flags,
            policy: &self.policy,
        }
    }

    fn mine(&self, height: i32, mut txs: Vec<Transaction>) -> Hash256 {
        txs.insert(0, coinbase(&self.params, height, 0));
        connect_regtest_block(&self.cs, &self.params, height, txs)
    }

    fn side(&self, prev: Hash256, mut txs: Vec<Transaction>, store: bool) -> Block {
        let parent = self.cs.header_entry(&prev).unwrap().unwrap();
        let height = parent.height + 1;
        txs.insert(0, coinbase(&self.params, height, 1));
        let time = parent.time + self.params.consensus.pow_target_spacing as u32;
        let block = Block {
            header: BlockHeader {
                version: CURRENT_VERSION,
                prev_block: prev,
                merkle_root: merkle_root(&txs.iter().map(id).collect::<Vec<_>>()),
                final_sapling_root: self.cs.sapling_root().unwrap(),
                time,
                bits: self
                    .cs
                    .next_work_required_bits(&prev, height, time.into(), &self.params.consensus)
                    .unwrap(),
                nonce: [1; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: txs,
        };
        let mut batch = WriteBatch::new();
        self.cs
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&block.header),
                &self.params.consensus,
                &mut batch,
                false,
            )
            .unwrap();
        if store {
            self.cs.store_unconnected_block_bytes(
                &mut batch,
                &block.header.hash(),
                &block.consensus_encode().unwrap(),
            );
        }
        self.cs.commit_batch(batch).unwrap();
        block
    }

    fn validate(&self, tx: &Transaction) -> ValidatedEntry {
        let prevouts = self.pool.lock().unwrap().prevouts_for_tx(tx);
        build_mempool_entry(
            &self.cs,
            &prevouts,
            &self.params,
            &self.flags,
            &self.policy,
            tx.clone(),
            tx.consensus_encode().unwrap(),
            true,
        )
        .unwrap()
    }

    fn admit(&self, tx: &Transaction) {
        let entry = self.validate(tx);
        self.pool.lock().unwrap().insert(entry).unwrap();
    }

    fn old_chain(&self) -> (Transaction, Transaction, Hash256) {
        let parent = spend(self.funding, 0, 90_000);
        let next = child(&parent);
        let first = self.mine(101, vec![parent.clone()]);
        self.mine(102, vec![next.clone()]);
        (parent, next, first)
    }
}

mod recovery;

#[tokio::test]
async fn reorg_restores_dependencies_and_prunes_conflicts_without_txindex() {
    let f = Fixture::new();
    let parent = spend(f.funding, 0, 90_000);
    let next = child(&parent);
    let grandchild = child(&next);
    let conflict = spend(f.funding, 1, 90_000);
    let shared = spend(f.funding, 2, 90_000);
    let free = spend(f.funding, 3, 100_000);
    f.mine(
        101,
        vec![
            parent.clone(),
            conflict.clone(),
            shared.clone(),
            free.clone(),
        ],
    );
    let original = f.mine(102, vec![next.clone()]);
    let live_conflict = spend(f.funding, 4, 90_000);
    let survivor = spend(f.funding, 5, 90_000);
    let stale = f.validate(&spend(f.funding, 6, 90_000));
    for tx in [
        &grandchild,
        &child(&grandchild),
        &child(&conflict),
        &child(&child(&conflict)),
        &child(&shared),
        &child(&free),
        &live_conflict,
        &child(&live_conflict),
        &survivor,
    ] {
        f.admit(tx);
    }
    let before = {
        let mut pool = f.pool.lock().unwrap();
        pool.prioritise_transaction(id(&survivor), 1.0, 77);
        pool.mark_recent_reject(id(&parent));
        pool.store_orphan(
            id(&shared),
            shared.consensus_encode().unwrap(),
            vec![shared.vin[0].prevout.clone()],
            true,
        );
        pool.revision()
    };
    let b1 = f.side(
        f.fork,
        vec![spend(f.funding, 1, 85_000), shared.clone()],
        true,
    );
    let b2 = f.side(b1.header.hash(), vec![spend(f.funding, 4, 82_000)], true);
    let b3 = f.side(b2.header.hash(), Vec::new(), true);
    assert!(
        crate::collect_missing_blocks_filtered(&f.cs, 32, true, |_, _| Ok(true))
            .unwrap()
            .is_none()
    );
    let (_tx, shutdown) = watch::channel(false);
    let settings = Arc::new(Settings {
        policy: Arc::new(f.policy.clone()),
        shutdown,
    });
    let missing = recover(
        &f.cs, &f.writer, &f.pool, &f.fees, &f.params, &f.flags, &settings, 32,
    )
    .await
    .unwrap();
    assert!(missing.is_empty());
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, b3.header.hash());
    assert!(f.cs.tx_location(&id(&shared)).unwrap().is_none());
    {
        let mut pool = f.pool.lock().unwrap();
        assert!(pool.revision() > before);
        assert_eq!(pool.orphan_count(), 0);
        assert!(!pool.is_recent_reject(&id(&parent)));
        let mut wanted = vec![
            id(&parent),
            id(&next),
            id(&grandchild),
            id(&child(&grandchild)),
            id(&child(&shared)),
            id(&survivor),
        ];
        wanted.sort();
        assert_eq!(pool.txids(), wanted);
        assert_eq!(pool.get(&id(&next)).unwrap().parents, vec![id(&parent)]);
        assert_eq!(pool.get(&id(&grandchild)).unwrap().parents, vec![id(&next)]);
        assert!(pool.get(&id(&child(&shared))).unwrap().parents.is_empty());
        assert_eq!(pool.get(&id(&survivor)).unwrap().fee_delta, 77);
        assert_eq!(pool.spender(&next.vin[0].prevout), Some(id(&next)));
        assert_eq!(
            pool.insert(stale).unwrap_err().kind,
            MempoolErrorKind::Internal
        );
    }

    // Switch back through formerly connected blocks, whose bytes now exist
    // only in flatfiles. Reconfirmed ancestors must detach their live children.
    let a3 = f.side(original, Vec::new(), true);
    let a4 = f.side(a3.header.hash(), Vec::new(), true);
    assert!(f.activation().run(&|| false).unwrap().disconnected);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, a4.header.hash());
    let pool = f.pool.lock().unwrap();
    assert!(!pool.contains(&id(&parent)));
    assert!(!pool.contains(&id(&next)));
    assert!(pool.get(&id(&grandchild)).unwrap().parents.is_empty());
    assert_eq!(pool.get(&id(&survivor)).unwrap().fee_delta, 77);
}

#[test]
fn reorg_failed_second_disconnect_replays_only_the_committed_prefix() {
    let f = Fixture::new();
    let (parent, next, first) = f.old_chain();
    f.admit(&child(&next));
    let b1 = f.side(f.fork, Vec::new(), true);
    let b2 = f.side(b1.header.hash(), Vec::new(), true);
    f.side(b2.header.hash(), Vec::new(), true);
    // A present record with an invalid checksum passes the availability check.
    f.cs.store()
        .put(Column::BlockUndo, &first, &[1, 2, 3])
        .unwrap();
    let err = f.activation().run(&|| false).err().unwrap();
    assert!(err.contains("undo"), "{err}");
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, first);
    let pool = f.pool.lock().unwrap();
    assert!(!pool.contains(&id(&parent)));
    assert!(pool.get(&id(&next)).unwrap().parents.is_empty());
    assert_eq!(
        pool.get(&id(&child(&next))).unwrap().parents,
        vec![id(&next)]
    );
}

#[test]
fn reorg_failed_second_connect_restores_the_original_branch_and_residents() {
    let f = Fixture::new();
    let (parent, next, _) = f.old_chain();
    let original = f.cs.best_block().unwrap().unwrap();
    let resident = spend(f.funding, 1, 90_000);
    f.admit(&resident);
    f.admit(&child(&resident));
    f.admit(&child(&next));
    let b1 = f.side(
        f.fork,
        vec![parent.clone(), spend(f.funding, 1, 87_000)],
        true,
    );
    let b2 = f.side(b1.header.hash(), vec![spend([91; 32], 0, 100)], true);
    f.side(b2.header.hash(), Vec::new(), true);
    let result = f.activation().run(&|| false).unwrap();
    assert_eq!(result.rejection.as_deref(), Some("missing input"));
    assert!(f
        .cs
        .header_entry(&b2.header.hash())
        .unwrap()
        .unwrap()
        .is_failed());
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original.hash);
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original.hash);
    assert!(f.cs.has_block_undo(&original.hash).unwrap());
    assert!(!f.cs.has_unconnected_block(&b2.header.hash()).unwrap());
    assert!(!f.activation().run(&|| false).unwrap().disconnected);
    let pool = f.pool.lock().unwrap();
    assert!(!pool.contains(&id(&parent)));
    assert!(!pool.contains(&id(&next)));
    assert!(pool.get(&id(&child(&next))).unwrap().parents.is_empty());
    assert!(pool.contains(&id(&resident)));
    assert_eq!(
        pool.get(&id(&child(&resident))).unwrap().parents,
        vec![id(&resident)]
    );
}

#[test]
fn reorg_bad_body_restores_flatfiles_and_can_retry_the_same_header() {
    let f = Fixture::new();
    f.old_chain();
    let original = f.cs.best_block().unwrap().unwrap();
    let b1 = f.side(f.fork, Vec::new(), true);
    let b2 = f.side(b1.header.hash(), Vec::new(), false);
    let b3 = f.side(b2.header.hash(), Vec::new(), true);
    let mut stripped = b2.clone();
    stripped.transactions[0].vout[0].value -= 1;
    let activation = f.activation();
    let result = activation
        .stage_and_run(
            b2.header.hash(),
            &stripped.consensus_encode().unwrap(),
            &|| false,
        )
        .unwrap();
    assert!(result.rejection.is_some());
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original.hash);
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, b3.header.hash());
    assert!(!f.cs.has_unconnected_block(&b2.header.hash()).unwrap());
    assert!(!f
        .cs
        .header_entry(&b2.header.hash())
        .unwrap()
        .unwrap()
        .is_failed());
    assert!(f.cs.block_location(&b1.header.hash()).unwrap().is_some());
    assert!(!activation.run(&|| false).unwrap().disconnected);
    let retry = activation
        .stage_and_run(b2.header.hash(), &b2.consensus_encode().unwrap(), &|| false)
        .unwrap();
    assert!(retry.disconnected && retry.rejection.is_none());
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, b3.header.hash());
}

#[test]
fn reorg_failed_header_on_a_known_path_does_not_pin_the_header_tip() {
    let f = Fixture::new();
    f.old_chain();
    let original = f.cs.best_block().unwrap().unwrap();
    let b1 = f.side(f.fork, Vec::new(), true);
    let b2 = f.side(b1.header.hash(), Vec::new(), true);
    f.side(b2.header.hash(), Vec::new(), true);
    let mut batch = WriteBatch::new();
    f.cs.mark_header_failed(&mut batch, &b2.header.hash())
        .unwrap();
    f.cs.commit_batch(batch).unwrap();
    assert!(!f.activation().run(&|| false).unwrap().disconnected);
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original.hash);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original.hash);
}

#[test]
fn reorg_rejected_extension_keeps_a_valid_higher_work_prefix() {
    let f = Fixture::new();
    f.old_chain();
    let b1 = f.side(f.fork, Vec::new(), true);
    let b2 = f.side(b1.header.hash(), Vec::new(), true);
    let b3 = f.side(b2.header.hash(), Vec::new(), true);
    let b4 = f.side(b3.header.hash(), vec![spend([77; 32], 0, 501)], true);
    f.side(b4.header.hash(), Vec::new(), true);
    let outcome = f.activation().run(&|| false).unwrap();
    assert_eq!(outcome.rejection.as_deref(), Some("missing input"));
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, b3.header.hash());
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, b3.header.hash());
}

#[test]
fn reorg_interrupted_before_a_late_rejection_recovers_even_at_equal_work() {
    for cancel_during_disconnect in [true, false] {
        let f = Fixture::new();
        let (_, _, first_old) = f.old_chain();
        let original = f.cs.best_block().unwrap().unwrap();
        let b1 = f.side(f.fork, Vec::new(), true);
        let b2 = f.side(b1.header.hash(), Vec::new(), true);
        let bad = f.side(b2.header.hash(), vec![spend([55; 32], 0, 7)], true);
        f.side(bad.header.hash(), Vec::new(), true);
        let stop_at = if cancel_during_disconnect {
            first_old
        } else {
            b2.header.hash()
        };
        let first = f
            .activation()
            .run(&|| f.cs.best_block().unwrap().unwrap().hash == stop_at)
            .unwrap();
        assert!(first.disconnected);
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, stop_at);
        assert_eq!(
            f.cs.store()
                .get(Column::Meta, REORG_FALLBACK)
                .unwrap()
                .unwrap(),
            original.hash
        );
        let retried = f.activation().run(&|| false).unwrap();
        assert_eq!(retried.rejection.as_deref(), Some("missing input"));
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original.hash);
        assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original.hash);
        assert_eq!(
            f.cs.store().get(Column::Meta, REORG_FALLBACK).unwrap(),
            None
        );
        assert!(!f.pool.lock().unwrap().is_reconciling());
    }
}

#[test]
fn reorg_visible_rejection_error_rewinds_header_atomically_and_resumes() {
    let f = Fixture::new();
    f.old_chain();
    let original = f.cs.best_block().unwrap().unwrap();
    let b1 = f.side(f.fork, Vec::new(), true);
    let bad = f.side(b1.header.hash(), vec![spend([12; 32], 0, 83)], true);
    f.side(bad.header.hash(), Vec::new(), true);
    // Two disconnects, one valid connect and the rejection itself.
    *f.cs.store().fail_after.lock().unwrap() = Some(4);
    let err = f.activation().run(&|| false).err().unwrap();
    assert_eq!(err, "injected after commit");
    assert!(f
        .cs
        .header_entry(&bad.header.hash())
        .unwrap()
        .unwrap()
        .is_failed());
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original.hash);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, b1.header.hash());
    assert!(!f.pool.lock().unwrap().is_reconciling());
    assert!(f.activation().run(&|| false).unwrap().disconnected);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original.hash);
    assert!(f.pool.lock().unwrap().txids().is_empty());
}

#[test]
fn reorg_waits_for_the_last_local_chunk_before_replaying_children() {
    let f = Fixture::new();
    // A free parent fails re-admission, but its child is valid when the
    // replacement confirms the parent beyond the first 256 blocks.
    let free = spend(f.funding, 0, 100_000);
    f.mine(101, vec![free.clone()]);
    f.admit(&child(&free));
    let mut prev = f
        .side(f.fork, vec![spend(f.funding, 9, 76_543)], true)
        .header
        .hash();
    let mut side = std::collections::HashSet::from([prev]);
    for _ in 1..260 {
        prev = f.side(prev, Vec::new(), true).header.hash();
        side.insert(prev);
    }
    let last = f.side(prev, vec![free.clone()], true).header.hash();
    side.insert(last);
    // Use a unique branch so concurrent regtests can share the notifier.
    let mut announce = crate::BLOCK_ANNOUNCE
        .get_or_init(|| tokio::sync::broadcast::channel(1024).0)
        .subscribe();
    let notify = crate::BLOCK_NOTIFY.get_or_init(|| Arc::new(tokio::sync::Notify::new()));
    let mut waiter = std::pin::pin!(notify.notified());
    waiter.as_mut().enable();
    let result = f.activation().run(&|| false).unwrap();
    assert!(result.disconnected && result.rejection.is_none());
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, last);
    assert!(waiter.as_mut().enable());
    let mut published = Vec::new();
    while let Ok(hash) = announce.try_recv() {
        if side.contains(&hash) {
            published.push(hash);
        }
    }
    assert_eq!(published, [last]);
    let pool = f.pool.lock().unwrap();
    assert!(!pool.contains(&id(&free)));
    assert!(pool.get(&id(&child(&free))).unwrap().parents.is_empty());
    assert_eq!(
        f.cs.store().get(Column::Meta, REORG_FALLBACK).unwrap(),
        None
    );
}

#[test]
fn reorg_replay_stops_on_shutdown_or_storage_halt_and_releases_the_pool() {
    let f = Fixture::new();
    for index in 0..10 {
        f.admit(&spend(f.funding, index, 90_000));
    }
    let finish = |cancelled: &dyn Fn() -> bool| {
        Replay::begin(&f.pool).unwrap().finish(
            &f.cs, &f.pool, &f.fees, &f.params, &f.flags, &f.policy, cancelled,
        )
    };
    let before = f.cs.store().reads.load(Ordering::Relaxed);
    finish(&|| f.cs.store().reads.load(Ordering::Relaxed) > before).unwrap();
    {
        let pool = f.pool.lock().unwrap();
        assert!(!pool.is_reconciling());
        assert!((1..10).contains(&pool.size()));
        for entry in pool.entries() {
            assert_eq!(pool.spender(&entry.tx.vin[0].prevout), Some(entry.txid));
        }
    }
    f.cs.store().halted.store(true, Ordering::Relaxed);
    let before = f.cs.store().reads.load(Ordering::Relaxed);
    let err = finish(&|| false).unwrap_err();
    assert!(err.contains("injected storage halt"), "{err}");
    assert_eq!(f.cs.store().reads.load(Ordering::Relaxed), before);
    let pool = f.pool.lock().unwrap();
    assert!(!pool.is_reconciling());
    assert_eq!(pool.size(), 0);
}

#[test]
fn reorg_cancellation_between_commits_finishes_replay_at_visible_tip() {
    let f = Fixture::new();
    let (parent, next, first) = f.old_chain();
    let b1 = f.side(f.fork, Vec::new(), true);
    let b2 = f.side(b1.header.hash(), Vec::new(), true);
    f.side(b2.header.hash(), Vec::new(), true);
    let activation = f.activation();
    assert!(!activation.run(&|| true).unwrap().disconnected);
    assert_eq!(f.cs.best_block().unwrap().unwrap().height, 102);
    assert!(
        activation
            .run(&|| f.cs.best_block().unwrap().unwrap().hash == first)
            .unwrap()
            .disconnected
    );
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, first);
    {
        let pool = f.pool.lock().unwrap();
        assert!(!pool.contains(&id(&parent)));
        assert!(pool.get(&id(&next)).unwrap().parents.is_empty());
    }
    assert!(activation.run(&|| false).unwrap().disconnected);
    let pool = f.pool.lock().unwrap();
    assert_eq!(pool.get(&id(&next)).unwrap().parents, vec![id(&parent)]);
}

#[tokio::test]
async fn reorg_dropped_recovery_stops_after_in_flight_commit_and_publishes_replay() {
    let f = Fixture::new();
    let (parent, next, first) = f.old_chain();
    f.admit(&child(&next));
    let b1 = f.side(f.fork, Vec::new(), true);
    let b2 = f.side(b1.header.hash(), Vec::new(), true);
    f.side(b2.header.hash(), Vec::new(), true);
    let (started_tx, started) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    *f.cs.store().pause.lock().unwrap() = Some((started_tx, resume_rx));
    let (_stop, shutdown) = watch::channel(false);
    let settings = Arc::new(Settings {
        policy: Arc::new(f.policy.clone()),
        shutdown,
    });
    // Losing the select drops the request while its first write is in flight.
    tokio::select! {
        thread = started => assert_ne!(thread.unwrap(), std::thread::current().id()),
        result = recover(
            &f.cs, &f.writer, &f.pool, &f.fees, &f.params, &f.flags, &settings, 32,
        ) => panic!("recovery exited before the first write: {result:?}"),
    }
    resume.send(()).unwrap();
    // The writer guard covers publication, so acquiring it observes the
    // completed replay without sleeps or polling.
    let writer = f.writer.clone();
    tokio::task::spawn_blocking(move || drop(writer.lock().unwrap()))
        .await
        .unwrap();
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, first);
    let pool = f.pool.lock().unwrap();
    assert!(!pool.is_reconciling());
    assert!(!pool.contains(&id(&parent)));
    assert!(pool.get(&id(&next)).unwrap().parents.is_empty());
    assert_eq!(
        pool.get(&id(&child(&next))).unwrap().parents,
        vec![id(&next)]
    );
}

#[test]
fn reorg_scan_keeps_steady_and_header_only_sync_on_the_fast_path() {
    let f = Fixture::new();
    let scan = || crate::collect_missing_blocks_filtered(&f.cs, 32, true, |_, _| Ok(true)).unwrap();
    assert_eq!(scan(), Some(Vec::new()));
    let first = f.side(f.fork, Vec::new(), false);
    let second = f.side(first.header.hash(), Vec::new(), false);
    // A body stored for another branch must not defeat the common path.
    let mut unrelated = WriteBatch::new();
    f.cs.store_unconnected_block_bytes(&mut unrelated, &[0xfe; 32], &[1]);
    f.cs.commit_batch(unrelated).unwrap();
    assert_eq!(
        scan(),
        Some(vec![first.header.hash(), second.header.hash()])
    );
    let mut batch = WriteBatch::new();
    f.cs.store_unconnected_block_bytes(
        &mut batch,
        &first.header.hash(),
        &first.consensus_encode().unwrap(),
    );
    f.cs.commit_batch(batch).unwrap();
    assert_eq!(scan(), None);
    let before = f.pool.lock().unwrap().revision();
    assert!(!f.activation().run(&|| false).unwrap().disconnected);
    assert_eq!(f.pool.lock().unwrap().revision(), before);
    assert_eq!(scan(), Some(vec![second.header.hash()]));
}

#[test]
fn reorg_verified_pipeline_waits_for_stored_bodies_and_enforces_pool_bytes() {
    use crate::{
        connect_pending, ConnectMetrics, ReceivedBlock, SyncMetrics, VerifyPool, VerifySettings,
    };
    use std::collections::{HashMap, VecDeque};

    let f = Fixture::new();
    let (parent, next, _) = f.old_chain();
    let cap = parent.consensus_encode().unwrap().len();
    *f.pool.lock().unwrap() = Mempool::new(cap);
    let b1 = f.side(f.fork, Vec::new(), false);
    let b2 = f.side(b1.header.hash(), Vec::new(), false);
    let b3 = f.side(b2.header.hash(), Vec::new(), false);
    let settings = VerifySettings {
        verify_workers: 2,
        verify_queue: 8,
        shielded_workers: 1,
        ibd_batch_bytes: 0,
    };
    let workers = VerifyPool::new(settings);
    let (_stop, shutdown) = watch::channel(false);
    let recovery = Settings {
        policy: Arc::new(f.policy.clone()),
        shutdown,
    };
    let run = |blocks: &[&Block]| {
        let mut received = HashMap::new();
        let mut pending = VecDeque::new();
        for block in blocks {
            let hash = block.header.hash();
            pending.push_back(hash);
            received.insert(
                hash,
                ReceivedBlock {
                    bytes: block.consensus_encode().unwrap(),
                    prev_block: block.header.prev_block,
                },
            );
        }
        connect_pending(
            &f.cs,
            &f.pool,
            &f.fees,
            &f.params,
            &f.flags,
            &SyncMetrics::default(),
            &settings,
            &workers,
            &ConnectMetrics::default(),
            &f.writer,
            &recovery,
            &mut pending,
            &mut received,
        )
        .unwrap();
    };
    run(&[&b1, &b2]);
    assert_eq!(f.cs.best_block().unwrap().unwrap().height, 102);
    assert_eq!(f.pool.lock().unwrap().revision(), 0);
    run(&[&b3]);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, b3.header.hash());
    let pool = f.pool.lock().unwrap();
    assert_eq!(pool.bytes(), cap);
    assert!(pool.contains(&id(&parent)));
    assert!(!pool.contains(&id(&next)));
    assert!(!pool.is_spent(&next.vin[0].prevout));
}

#[test]
#[cfg(feature = "operator")]
fn reorg_submitblock_uses_configured_policy_and_keeps_valid_dependencies() {
    use std::fmt::Write;
    let f = Fixture::new();
    let parent = spend(f.funding, 0, 90_000);
    let next = child(&parent);
    let free = spend(f.funding, 1, 100_000);
    f.mine(101, vec![parent.clone(), free.clone()]);
    f.mine(102, vec![next.clone()]);
    f.admit(&child(&free));

    let mut prev = f.fork;
    for _ in 0..3 {
        let block = f.side(prev, Vec::new(), false);
        prev = block.header.hash();
        let mut hex = String::new();
        for byte in block.consensus_encode().unwrap() {
            write!(&mut hex, "{byte:02x}").unwrap();
        }
        let response = crate::rpc::rpc_submitblock(
            &f.cs,
            &f.writer,
            &f.pool,
            &f.fees,
            vec![serde_json::Value::String(hex)],
            &f.params,
            &f.flags,
            &f.policy,
            &|| false,
        )
        .unwrap();
        // The headers are already known, as in the peer header pipeline.
        assert_eq!(response.as_str(), Some("duplicate"));
    }
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, prev);
    let pool = f.pool.lock().unwrap();
    assert_eq!(pool.size(), 2);
    assert!(pool.contains(&id(&parent)));
    assert_eq!(pool.get(&id(&next)).unwrap().parents, vec![id(&parent)]);
    assert!(!pool.contains(&id(&free)));
    assert!(!pool.contains(&id(&child(&free))));
}

#[test]
fn reorg_rechecks_package_limits_after_parent_becomes_unconfirmed() {
    use crate::mempool::MAX_MEMPOOL_ANCESTORS;
    let f = Fixture::new();
    let (parent, next, _) = f.old_chain();
    let mut tx = next.clone();
    let mut ids = vec![id(&parent), id(&next)];
    for _ in 0..MAX_MEMPOOL_ANCESTORS {
        tx = child(&tx);
        f.admit(&tx);
        ids.push(id(&tx));
    }
    let b1 = f.side(f.fork, Vec::new(), true);
    let b2 = f.side(b1.header.hash(), Vec::new(), true);
    f.side(b2.header.hash(), Vec::new(), true);
    f.activation().run(&|| false).unwrap();
    let pool = f.pool.lock().unwrap();
    assert_eq!(
        pool.snapshot_topological()
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        ids[..MAX_MEMPOOL_ANCESTORS]
    );
    assert_eq!(pool.orphan_count(), 0);
}

#[test]
fn reorg_visible_commit_errors_count_the_applied_disconnect_and_reconnect_once() {
    let f = Fixture::new();
    let (parent, next, first) = f.old_chain();
    f.admit(&child(&next));
    let b1 = f.side(f.fork, vec![parent.clone()], true);
    let b2 = f.side(b1.header.hash(), vec![next.clone()], true);
    let b3 = f.side(b2.header.hash(), Vec::new(), true);
    let activation = f.activation();
    for (count, expected) in [(1, first), (2, b1.header.hash())] {
        *f.cs.store().fail_after.lock().unwrap() = Some(count);
        let error = activation.run(&|| false).err().unwrap();
        assert_eq!(error, "injected after commit");
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, expected);
        let pool = f.pool.lock().unwrap();
        assert_eq!(pool.size(), 2);
        assert!(!pool.contains(&id(&parent)));
        assert!(pool.get(&id(&next)).unwrap().parents.is_empty());
        assert_eq!(
            pool.get(&id(&child(&next))).unwrap().parents,
            vec![id(&next)]
        );
    }
    // Remaining stored bodies extend the visible tip, so the third call
    // performs only ordinary mined/conflict removal and no second replay.
    assert!(!activation.run(&|| false).unwrap().disconnected);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, b3.header.hash());
    let pool = f.pool.lock().unwrap();
    assert_eq!(pool.size(), 1);
    assert!(pool.get(&id(&child(&next))).unwrap().parents.is_empty());
}

// A winning header chain can be hundreds of blocks ahead of download. The
// local safety window follows applied blocks, even inside an unflushed batch.
#[test]
fn buffered_reorg_with_large_header_lead_preserves_recent_undo() {
    for lead in [304, 305, 500] {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::Store::memory());
        let cs = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            FlatFileStore::new(dir.path(), 1 << 20).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", 1 << 20).unwrap(),
            64,
            ChainStateOptions::standard(),
        );
        let writer = Mutex::new(());
        let flags = ValidationFlags::default();
        let params = chain_params(Network::Regtest);
        ensure_genesis(&cs, &params, &flags, None, &writer).unwrap();
        let mut guard = crate::IbdBatchGuard::enter(&cs, &writer, true, 16 << 20).unwrap();
        assert!(store.ibd_overlay_metrics().active);
        let common = connect_regtest_block(&cs, &params, 1, vec![coinbase(&params, 1, 0)]);
        let mut prev = common;
        let mut winning_hash = [0; 32];
        let stored_through = if lead == 500 { 270 } else { 4 };
        let mut delayed = None;
        for height in 2..=3 + lead {
            let parent = cs.header_entry(&prev).unwrap().unwrap();
            let time = parent.time + params.consensus.pow_target_spacing as u32;
            let txs = if height <= stored_through {
                vec![coinbase(&params, height, 1)]
            } else {
                Vec::new()
            };
            let header = BlockHeader {
                version: CURRENT_VERSION,
                prev_block: prev,
                merkle_root: merkle_root(&txs.iter().map(id).collect::<Vec<_>>()),
                final_sapling_root: cs.sapling_root().unwrap(),
                time,
                bits: cs
                    .next_work_required_bits(&prev, height, time.into(), &params.consensus)
                    .unwrap(),
                nonce: [1; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            prev = header.hash();
            let mut batch = WriteBatch::new();
            cs.insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut batch,
                false,
            )
            .unwrap();
            if height <= stored_through {
                let bytes = Block {
                    header,
                    transactions: txs,
                }
                .consensus_encode()
                .unwrap();
                if height == 3 {
                    delayed = Some((prev, bytes));
                } else {
                    cs.store_unconnected_block_bytes(&mut batch, &prev, &bytes);
                }
                winning_hash = prev;
            }
            cs.commit_batch(batch).unwrap();
        }
        for h in 2..=3 {
            let hash = connect_regtest_block(&cs, &params, h, vec![coinbase(&params, h, 0)]);
            assert!(
                cs.has_block_undo(&hash).unwrap(),
                "lost height {h} with lead {lead}"
            );
        }
        assert_eq!(
            cs.best_header().unwrap().unwrap().height - cs.best_block().unwrap().unwrap().height,
            lead
        );
        let activation = Activation {
            chainstate: &cs,
            write_lock: &writer,
            mempool: &Mutex::new(Mempool::new(1_000_000)),
            fee_estimator: &Mutex::new(FeeEstimator::new(1000)),
            params: &params,
            flags: &flags,
            policy: &MempoolPolicy::standard(1000, false),
        };
        // Even with the first body on disk, a gap at the second body
        // stops planning before walking hundreds of later headers.
        let checks = std::cell::Cell::new(0);
        let waiting = activation
            .run(&|| {
                checks.set(checks.get() + 1);
                false
            })
            .unwrap();
        assert!(!waiting.disconnected);
        assert!(checks.get() < 64, "walked {} headers", checks.get());
        let (hash, bytes) = delayed.unwrap();
        let activated = activation.stage_and_run(hash, &bytes, &|| false).unwrap();
        assert!(activated.disconnected && activated.rejection.is_none());
        assert_eq!(
            cs.best_block().unwrap().unwrap().hash,
            winning_hash,
            "lead {lead}"
        );
        guard.flush_and_disable().unwrap();
        assert!(!store.ibd_overlay_metrics().active);
        assert_eq!(cs.best_block().unwrap().unwrap().hash, winning_hash);
        assert!(cs.has_block_undo(&winning_hash).unwrap());
        assert_eq!(cs.best_header().unwrap().unwrap().hash, prev);
    }
}
