use super::*;
use fluxd_chainstate::{flatfiles::FlatFileStore, validation::ValidationFlags};
use fluxd_consensus::params::{chain_params, Network};
use fluxd_primitives::transaction::Transaction;
use fluxd_storage::memory::MemoryStore;

const WALL_TIME: u64 = 1_700_000_000;

fn id(n: usize) -> Hash256 {
    let mut hash = [0; 32];
    hash[..8].copy_from_slice(&(n as u64).to_le_bytes());
    hash
}

fn entry(n: usize, time: u64, fee: i64) -> MempoolEntry {
    MempoolEntry {
        txid: id(n),
        tx: Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID,
            vin: Vec::new(),
            vout: Vec::new(),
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
        },
        raw: vec![0; 250],
        time,
        height: 100,
        fee,
        value_in: 10_000,
        modified_size: 250,
        sigops: 0,
        priority: 0.0,
        was_clear_at_entry: true,
        fee_delta: 0,
        priority_delta: 0.0,
        spent_outpoints: Vec::new(),
        parents: Vec::new(),
    }
}

fn pool_with(count: usize) -> Mempool {
    let mut pool = Mempool::new((1024 * 1024).max(count * 250));
    for n in 0..count {
        pool.insert(entry(n, WALL_TIME - MIN_AGE_SECS, 1_000))
            .unwrap();
    }
    pool
}

#[test]
fn independent_timers_hold_late_arrivals_and_coalesce_duplicates() {
    let pool = pool_with(2);
    let mut a = TxAnnouncements::inbound();
    let mut b = TxAnnouncements::inbound();
    let now = Instant::now();
    a.enqueue_at(id(0), now);
    b.enqueue_at(id(0), now);
    let due = a.deadline();
    let other_due = b.deadline();
    for deadline in [due, other_due] {
        assert!(
            (Duration::from_millis(500)..=Duration::from_millis(2500)).contains(&(deadline - now))
        );
    }

    let late = due - Duration::from_millis(1);
    a.enqueue_at(id(0), late);
    a.enqueue_at(id(1), late);
    assert_eq!(a.deadline(), due);
    assert_eq!(a.pending.len(), 2);
    assert_eq!(a.collect(&pool, late, WALL_TIME), None);
    assert_eq!(a.collect(&pool, due, WALL_TIME), Some(vec![id(0)]));
    assert!(a.deadline() >= due + Duration::from_millis(500));
    assert_eq!(a.collect(&pool, a.deadline(), WALL_TIME), Some(vec![id(1)]));
    assert!(a.pending.is_empty());
    assert!(a.queued.is_empty());
    assert_eq!(b.deadline(), other_due);
    assert_eq!(b.collect(&pool, other_due, WALL_TIME), Some(vec![id(0)]));
}

#[test]
fn burst_has_a_hard_queue_cap_and_no_catch_up_after_a_blocked_send() {
    let mut relay = TxAnnouncements::inbound();
    let pool = pool_with(PENDING_CAP + 1);
    let now = Instant::now();
    for n in 0..=PENDING_CAP {
        relay.enqueue_at(id(n), now);
    }
    assert_eq!(relay.pending.len(), PENDING_CAP);
    assert_eq!(relay.queued.len(), PENDING_CAP);
    let due = relay.deadline();
    let first = relay.collect(&pool, due, WALL_TIME).unwrap();
    assert_eq!(first, (0..MAX_BATCH).map(id).collect::<Vec<_>>());
    let done = due + Duration::from_secs(10);
    relay.sent(first, done);
    assert!(relay.deadline() > done);
    assert!(relay.collect(&pool, done, WALL_TIME).is_none());
    assert_eq!(relay.pending.len(), PENDING_CAP - MAX_BATCH);
    relay.enqueue_at(id(PENDING_CAP), done);
    assert_eq!(relay.queued.len(), PENDING_CAP - MAX_BATCH + 1);
}

#[test]
fn live_fee_known_and_removal_checks_apply_to_hints_and_requests() {
    let mut pool = pool_with(3);
    pool.insert(entry(3, WALL_TIME, 999)).unwrap();
    let mut relay = TxAnnouncements::inbound();
    let now = Instant::now();
    for n in 0..4 {
        relay.enqueue_at(id(n), now);
    }
    relay.request_mempool();
    // Change all three inputs between queuing and the send.
    touch_known(&mut relay.known, id(0));
    pool.remove(&id(1)).unwrap();
    relay.fee_filter = 4000;
    let due = relay.deadline();
    let ids = relay.collect(&pool, due, WALL_TIME).unwrap();
    assert_eq!(ids, vec![id(2)]); // Exactly 4,000 per kB.
    assert!(!relay.known.contains(&id(2)));
    relay.sent(ids, due);
    relay.enqueue_at(id(2), due);
    assert!(relay.pending.is_empty());
    assert!(!relay.known.contains(&id(3)));
    relay.fee_filter = 3996;
    relay.enqueue_at(id(3), due);
    assert_eq!(
        relay.collect(&pool, relay.deadline(), WALL_TIME),
        Some(vec![id(3)])
    );
}

#[test]
fn startup_and_recovery_are_delayed_bounded_and_skip_known_ids() {
    let mut pool = pool_with(RECOVERY_BATCH * 3);
    let before = Instant::now();
    let mut relay = TxAnnouncements::outbound();
    let first = relay.deadline();
    assert!(first >= before + Duration::from_millis(500));
    assert!(first <= Instant::now() + Duration::from_millis(2500));
    assert_eq!(relay.collect(&pool, before, WALL_TIME), None);
    let initial = relay.collect(&pool, first, WALL_TIME).unwrap();
    assert_eq!(initial.len(), RECOVERY_BATCH);
    relay.sent(initial, first);
    let next = relay.deadline();
    assert!((Duration::from_secs(300)..=Duration::from_secs(900)).contains(&(next - first)));
    assert!(relay
        .collect(&pool, first + Duration::from_secs(60), WALL_TIME)
        .is_none());
    let recovered = relay.collect(&pool, next, WALL_TIME).unwrap();
    assert_eq!(recovered.len(), RECOVERY_BATCH);
    assert!(recovered.iter().all(|txid| !relay.known.contains(txid)));

    pool.clear();
    pool.insert(entry(1, WALL_TIME - MIN_AGE_SECS, 1000))
        .unwrap();
    pool.insert(entry(2, WALL_TIME - MIN_AGE_SECS + 1, 1000))
        .unwrap();
    pool.insert(entry(3, WALL_TIME - MIN_AGE_SECS, 999))
        .unwrap();
    pool.insert(entry(4, WALL_TIME - MIN_AGE_SECS, 1000))
        .unwrap();
    for mut peer in [TxAnnouncements::inbound(), TxAnnouncements::outbound()] {
        peer.fee_filter = 4000;
        touch_known(&mut peer.known, id(4));
        let mut expected = vec![id(1)];
        if peer.initial {
            expected.push(id(2));
        }
        let mut ids = peer.collect(&pool, peer.deadline(), WALL_TIME).unwrap();
        ids.sort();
        assert_eq!(ids, expected);
    }
}

#[test]
fn requests_page_without_restarts_or_echoing_an_overlapping_hint() {
    let pool = pool_with(SCAN_WINDOW + 1);
    let mut relay = TxAnnouncements::inbound();
    let first = pool.entries().next().unwrap().txid;
    relay.enqueue(first);
    relay.request_mempool();
    let mut seen = HashSet::new();
    for _ in 0..=SCAN_WINDOW / MAX_BATCH {
        let due = relay.deadline();
        let ids = relay.collect(&pool, due, WALL_TIME).unwrap();
        assert!(ids.len() <= MAX_BATCH);
        assert!(ids.iter().all(|txid| seen.insert(*txid)));
        relay.sent(ids, due);
        let Some(cursor) = relay.request else { break };
        relay.request_mempool();
        assert_eq!(relay.request, Some(cursor));
    }
    assert!(relay.request.is_none());
    assert_eq!(seen.len(), pool.size());
    relay.request_mempool();
    assert_eq!(relay.collect(&pool, relay.deadline(), WALL_TIME), None);
    assert_eq!(relay.request, Some(SCAN_WINDOW));
    assert_eq!(
        relay.collect(&pool, relay.deadline(), WALL_TIME),
        Some(vec![])
    );
}

#[test]
fn shuffled_batches_preserve_membership_and_do_not_follow_arrival_order() {
    use rand::{rngs::StdRng, SeedableRng};

    let pool = Mutex::new(pool_with(MAX_BATCH));
    let mut rng = StdRng::seed_from_u64(42);
    let now = Instant::now();
    let arrival: Vec<_> = (0..MAX_BATCH).map(id).collect();
    let mut previous = arrival.clone();
    for mut relay in [TxAnnouncements::inbound(), TxAnnouncements::outbound()] {
        for hash in &arrival {
            relay.enqueue_at(*hash, now);
        }
        let ids = relay
            .shuffled_batch(
                pool.lock().unwrap(),
                now + Duration::from_secs(3),
                WALL_TIME,
                &mut rng,
            )
            .unwrap();
        assert_ne!(ids, arrival);
        assert_ne!(ids, previous);
        let mut ordered = ids.clone();
        ordered.sort_unstable();
        assert_eq!(ordered, arrival);
        previous = ids;
    }
}

#[test]
fn last_request_page_stops_at_fifty_thousand_even_with_more_entries() {
    let pool = pool_with(50_003);
    assert_eq!(pool.size(), 50_003);
    let last = pool.entries().nth(49_999).unwrap().txid;
    let mut relay = TxAnnouncements::inbound();
    relay.request_mempool();
    relay.request = Some(49_999);
    assert_eq!(
        relay.collect(&pool, relay.deadline(), WALL_TIME),
        Some(vec![last])
    );
    assert_eq!(relay.request, None);
}

#[test]
fn known_inventory_rolls_without_forgetting_recent_announcements() {
    let mut known = KnownInventory::default();
    for n in 0..INVENTORY_LIMIT {
        assert!(touch_known(&mut known, id(n)));
    }
    assert!(!touch_known(&mut known, id(0)));
    assert!(known.contains(&id(0)));
    assert!(known.contains(&id(INVENTORY_LIMIT - 1)));
    assert!(known.current.len() + known.previous.len() <= INVENTORY_LIMIT);
}

fn chain() -> (
    tempfile::TempDir,
    Arc<ChainState<MemoryStore>>,
    Arc<ChainParams>,
) {
    let dir = tempfile::tempdir().unwrap();
    let chain = ChainState::new(
        Arc::new(MemoryStore::new()),
        FlatFileStore::new(dir.path(), 10_000_000).unwrap(),
        FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).unwrap(),
    );
    (
        dir,
        Arc::new(chain),
        Arc::new(chain_params(Network::Regtest)),
    )
}

#[tokio::test]
async fn missing_chain_defers_both_paths_and_rechecks_the_pool_on_resume() {
    let (_dir, chain, params) = chain();
    let pool = Mutex::new(pool_with(3));
    let mut peers = [TxAnnouncements::inbound(), TxAnnouncements::outbound()];
    for peer in &mut peers {
        let now = Instant::now();
        peer.enqueue_at(id(0), now - Duration::from_secs(3));
        peer.enqueue_at(id(1), now - Duration::from_secs(3));
        peer.next_recovery = now;
        peer.request_mempool();
        assert_eq!(peer.next_batch(&chain, &params, &pool).await.unwrap(), None);
        assert!(peer.deadline() >= now + Duration::from_secs(15));
        let retry = peer.deadline();
        peer.enqueue_at(id(2), now - Duration::from_secs(3));
        assert_eq!(peer.deadline(), retry);
        assert_eq!(peer.pending.len(), 3);
    }

    crate::ensure_genesis(
        &chain,
        &params,
        &ValidationFlags::default(),
        None,
        &Mutex::new(()),
    )
    .unwrap();
    pool.lock().unwrap().remove(&id(1)).unwrap();
    for peer in &mut peers {
        touch_known(&mut peer.known, id(2));
        peer.next_send = Some(Instant::now());
        assert_eq!(
            peer.next_batch(&chain, &params, &pool).await.unwrap(),
            Some(vec![id(0)])
        );
        assert!(peer.pending.is_empty());
    }
}

#[tokio::test]
async fn idle_and_reconciling_pools_do_not_trigger_sync_reads_or_drop_pending_work() {
    let (_dir, chain, params) = chain();
    let pool = Mutex::new(pool_with(0));
    let mut peer = TxAnnouncements::outbound();
    peer.next_recovery = Instant::now();
    assert_eq!(peer.next_batch(&chain, &params, &pool).await.unwrap(), None);
    // With no tip a sync read would have installed the short IBD retry.
    assert!(peer.next_send.is_none());
    assert!(!peer.initial);

    pool.lock()
        .unwrap()
        .insert(entry(0, WALL_TIME, 1000))
        .unwrap();
    let _replay = crate::mempool::reorg::Replay::begin(&pool).unwrap();
    peer.enqueue_at(id(0), Instant::now() - Duration::from_secs(3));
    assert_eq!(peer.next_batch(&chain, &params, &pool).await.unwrap(), None);
    assert_eq!(peer.pending.len(), 1);
    assert!(peer.next_send.is_some());
}

#[tokio::test]
async fn empty_request_waits_for_the_synced_timer_and_gets_an_empty_inventory() {
    let (_dir, chain, params) = chain();
    let pool = Mutex::new(pool_with(0));
    let mut peer = TxAnnouncements::inbound();
    peer.request_mempool();
    peer.next_send = Some(Instant::now());
    assert_eq!(peer.next_batch(&chain, &params, &pool).await.unwrap(), None);
    crate::ensure_genesis(
        &chain,
        &params,
        &ValidationFlags::default(),
        None,
        &Mutex::new(()),
    )
    .unwrap();
    peer.next_send = Some(Instant::now());
    assert_eq!(
        peer.next_batch(&chain, &params, &pool).await.unwrap(),
        Some(Vec::new())
    );
    assert!(peer.request.is_none());
    assert!(peer.next_send.is_none());
}

#[test]
fn peer_inventory_suppresses_echoes_even_after_the_request_limit() {
    let mut vectors: Vec<_> = (0..=2048)
        .map(|n| InventoryVector {
            inv_type: MSG_TX,
            hash: id(n),
        })
        .collect();
    vectors.push(InventoryVector {
        inv_type: crate::p2p::MSG_BLOCK,
        hash: id(2049),
    });
    for mut relay in [TxAnnouncements::inbound(), TxAnnouncements::outbound()] {
        assert!(relay.known.note_tx_inv(&vectors));
        relay.enqueue(id(2048));
        relay.enqueue(id(2049));
        assert_eq!(relay.queued, HashSet::from([id(2049)]));
    }
}

#[test]
fn contended_pool_defers_without_waiting_or_losing_pending_hints() {
    let mut relay = TxAnnouncements::inbound();
    let pool = Mutex::new(pool_with(1));
    let _held = pool.lock().unwrap();
    let now = Instant::now();
    relay.enqueue_at(id(0), now - Duration::from_secs(3));
    assert!(relay.ready_pool(&pool).unwrap().is_none());
    assert!(relay.deadline() > now);
    assert_eq!(relay.queued, HashSet::from([id(0)]));
}

#[tokio::test]
async fn cancelling_a_queued_sync_check_never_consumes_the_batch() {
    let (_dir, chain, params) = chain();
    let pool = Mutex::new(pool_with(1));
    let mut relay = TxAnnouncements::inbound();
    relay.enqueue_at(id(0), Instant::now() - Duration::from_secs(3));
    // Force the sync check to yield, then cancel it as a peer shutdown does.
    let slots = super::super::TX_RELAY_SYNC_READS
        .acquire_many(4)
        .await
        .unwrap();
    tokio::select! {
        biased;
        result = relay.next_batch(&chain, &params, &pool) => panic!("unexpected send {result:?}"),
        _ = std::future::ready(()) => {}
    }
    drop(slots);
    assert_eq!(relay.pending.len(), 1);
    assert!(!relay.known.contains(&id(0)));
    assert!(pool.try_lock().is_ok());
}
