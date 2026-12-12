//! Per-connection transaction inventory. The broadcast channel only supplies
//! hints. Neither a queued ID nor a previous fee check authorizes a send.

use std::collections::{HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_consensus::{params::ChainParams, Hash256};
use fluxd_storage::KeyValueStore;
use rand::{seq::SliceRandom, Rng};
use tokio::time::Instant;

use super::relay_waiting;
use crate::mempool::{Mempool, MempoolEntry};
use crate::p2p::{InventoryVector, Peer, MSG_TX};
use crate::p2p_server::{send_inv_tx_limited, InboundRateLimiter};

const PENDING_CAP: usize = 512;
const MAX_BATCH: usize = 64;
const MIN_DELAY_MS: u64 = 500;
const MAX_DELAY_MS: u64 = 2_500;
const RECOVERY_BATCH: usize = 16;
const MIN_AGE_SECS: u64 = 60;
const SCAN_WINDOW: usize = 256;
const INVENTORY_LIMIT: usize = 50_000;

fn trickle_delay() -> Duration {
    Duration::from_millis(rand::thread_rng().gen_range(MIN_DELAY_MS..=MAX_DELAY_MS))
}

fn recovery_delay() -> Duration {
    Duration::from_secs(rand::thread_rng().gen_range(300..=900))
}

// Two generations of keyed fingerprints keep the per-connection cache
// small. A collision can suppress an inventory hint. This cache never
// decides transaction admission or getdata.
#[derive(Default)]
pub(crate) struct KnownInventory {
    key: RandomState,
    current: HashSet<u64>,
    previous: HashSet<u64>,
}

impl KnownInventory {
    // Remember every transaction in the message, even those beyond the
    // request cap. Avoid allocating another copy of a large inv payload.
    pub(crate) fn note_tx_inv(&mut self, vectors: &[InventoryVector]) -> bool {
        let mut any = false;
        for vector in vectors {
            if vector.inv_type == MSG_TX {
                touch_known(self, vector.hash);
                any = true;
            }
        }
        any
    }

    fn contains(&self, hash: &Hash256) -> bool {
        let id = self.key.hash_one(hash);
        self.current.contains(&id) || self.previous.contains(&id)
    }
}

pub(crate) fn touch_known(known: &mut KnownInventory, hash: Hash256) -> bool {
    let id = known.key.hash_one(hash);
    if known.current.contains(&id) {
        return false;
    }
    let fresh = !known.previous.contains(&id);
    if known.current.len() == INVENTORY_LIMIT / 2 {
        std::mem::swap(&mut known.current, &mut known.previous);
        known.current.clear();
    }
    known.current.insert(id);
    fresh
}

pub(crate) struct TxAnnouncements {
    pub(crate) known: KnownInventory,
    pub(crate) fee_filter: i64,
    pending: VecDeque<(Hash256, Instant)>,
    queued: HashSet<Hash256>,
    next_send: Option<Instant>,
    next_recovery: Instant,
    initial: bool,
    // A solicited mempool reply advances through the live map in small
    // windows. Mutations can reorder it, so this is a best-effort cursor.
    request: Option<usize>,
}

impl TxAnnouncements {
    pub(crate) fn inbound() -> Self {
        Self {
            known: KnownInventory::default(),
            fee_filter: 0,
            pending: VecDeque::new(),
            queued: HashSet::new(),
            next_send: None,
            next_recovery: Instant::now() + recovery_delay(),
            initial: false,
            request: None,
        }
    }

    pub(crate) fn outbound() -> Self {
        Self {
            initial: true,
            next_recovery: Instant::now() + trickle_delay(),
            ..Self::inbound()
        }
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.next_send
            .map_or(self.next_recovery, |send| send.min(self.next_recovery))
    }

    pub(crate) fn enqueue(&mut self, txid: Hash256) {
        self.enqueue_at(txid, Instant::now());
    }

    fn enqueue_at(&mut self, txid: Hash256, now: Instant) {
        // Preserve older work under sustained load. Lagged or excess hints
        // can still be picked up by the independent recovery timer.
        if self.pending.len() >= PENDING_CAP
            || self.known.contains(&txid)
            || !self.queued.insert(txid)
        {
            return;
        }
        self.pending
            .push_back((txid, now + Duration::from_millis(MIN_DELAY_MS)));
        self.next_send.get_or_insert_with(|| now + trickle_delay());
    }

    pub(crate) fn request_mempool(&mut self) {
        self.request.get_or_insert(0);
        self.next_send
            .get_or_insert_with(|| Instant::now() + trickle_delay());
    }

    pub(crate) async fn flush<S: KeyValueStore + 'static>(
        &mut self,
        peer: &mut Peer,
        limiter: &mut InboundRateLimiter,
        chainstate: &Arc<ChainState<S>>,
        params: &Arc<ChainParams>,
        mempool: &Mutex<Mempool>,
    ) -> Result<(), String> {
        if let Some(ids) = self.next_batch(chainstate, params, mempool).await? {
            send_inv_tx_limited(peer, limiter, &ids).await?;
            self.sent(ids, Instant::now());
        }
        Ok(())
    }

    fn sent(&mut self, ids: Vec<Hash256>, now: Instant) {
        for id in ids {
            touch_known(&mut self.known, id);
        }
        // A blocked write or overlapping deadlines must not cause a burst.
        let earliest = now + Duration::from_millis(MIN_DELAY_MS);
        self.next_send = self.next_send.map(|send| send.max(earliest));
        self.next_recovery = self.next_recovery.max(earliest);
    }

    fn wait_for_recovery(&mut self) {
        self.initial = false;
        self.next_send = None;
        self.next_recovery = Instant::now() + recovery_delay();
    }

    fn defer(&mut self, delay: Duration) {
        // Keep new notifications from bypassing the backoff during IBD.
        let retry = Instant::now() + delay;
        self.next_send = Some(retry);
        self.next_recovery = self.next_recovery.max(retry);
    }

    fn ready_pool<'a>(
        &mut self,
        mempool: &'a Mutex<Mempool>,
    ) -> Result<Option<MutexGuard<'a, Mempool>>, String> {
        match mempool.try_lock() {
            Ok(pool) if !pool.is_reconciling() => Ok(Some(pool)),
            Err(TryLockError::Poisoned(_)) => Err("mempool lock poisoned".into()),
            _ => {
                self.defer(trickle_delay());
                Ok(None)
            }
        }
    }

    async fn next_batch<S: KeyValueStore + 'static>(
        &mut self,
        chainstate: &Arc<ChainState<S>>,
        params: &Arc<ChainParams>,
        mempool: &Mutex<Mempool>,
    ) -> Result<Option<Vec<Hash256>>, String> {
        if self.deadline() > Instant::now() {
            return Ok(None);
        }

        // An idle peer with an empty pool during initial sync costs no
        // chain reads or worker jobs. Do not hold the guard over I/O.
        {
            let Some(pool) = self.ready_pool(mempool)? else {
                return Ok(None);
            };
            if pool.size() == 0 && self.request.is_none() {
                self.pending.clear();
                self.queued.clear();
                self.wait_for_recovery();
                return Ok(None);
            }
        }

        if relay_waiting(chainstate, params).await? {
            if self.pending.is_empty() && self.request.is_none() {
                // A passive refresh does not warrant frequent IBD polling.
                self.wait_for_recovery();
            } else {
                self.defer(Duration::from_secs(rand::thread_rng().gen_range(15..=30)));
            }
            return Ok(None);
        }

        let Some(pool) = self.ready_pool(mempool)? else {
            return Ok(None);
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Ok(self.shuffled_batch(pool, Instant::now(), now_secs, &mut rand::thread_rng()))
    }

    fn shuffled_batch(
        &mut self,
        pool: MutexGuard<'_, Mempool>,
        now: Instant,
        now_secs: u64,
        rng: &mut impl Rng,
    ) -> Option<Vec<Hash256>> {
        let mut ids = self.collect(&pool, now, now_secs)?;
        drop(pool);
        ids.shuffle(rng);
        Some(ids)
    }

    fn eligible(&self, entry: &MempoolEntry) -> bool {
        if self.known.contains(&entry.txid) {
            return false;
        }
        let size = i64::try_from(entry.size().max(1)).unwrap_or(i64::MAX);
        self.fee_filter <= 0 || entry.fee.saturating_mul(1000) / size >= self.fee_filter
    }

    fn collect(&mut self, pool: &Mempool, now: Instant, now_secs: u64) -> Option<Vec<Hash256>> {
        let mut ids = Vec::new();
        let send = self.next_send.is_some_and(|deadline| now >= deadline);
        if send {
            while ids.len() < MAX_BATCH {
                let Some(&(txid, ready)) = self.pending.front() else {
                    break;
                };
                if ready > now {
                    break;
                }
                self.pending.pop_front();
                self.queued.remove(&txid);
                if pool.get(&txid).is_some_and(|entry| self.eligible(entry)) {
                    ids.push(txid);
                }
            }
        }

        let mut empty_reply = false;
        // HashMap iterators seek linearly. Bound both that walk and the
        // number of candidate entries inspected after the offset.
        let view = pool.size().min(INVENTORY_LIMIT);
        if let Some(mut cursor) = self.request.filter(|_| send && ids.len() < MAX_BATCH) {
            for entry in pool
                .entries()
                .skip(cursor)
                .take(view.saturating_sub(cursor).min(SCAN_WINDOW))
            {
                cursor += 1;
                if self.eligible(entry)
                    && !self.queued.contains(&entry.txid)
                    && !ids.contains(&entry.txid)
                {
                    ids.push(entry.txid);
                    if ids.len() == MAX_BATCH {
                        break;
                    }
                }
            }
            self.request = (cursor < view).then_some(cursor);
            empty_reply = self.request.is_none() && ids.is_empty();
        } else if now >= self.next_recovery && view > 0 && ids.len() < MAX_BATCH {
            // Rotate the sample across the bounded inventory view instead of
            // repeatedly taking the same prefix. No full-pool allocation.
            let start = rand::thread_rng().gen_range(0..view);
            let limit = (ids.len() + RECOVERY_BATCH).min(MAX_BATCH);
            for entry in pool
                .entries()
                .take(view)
                .skip(start)
                .chain(pool.entries().take(start))
                .take(SCAN_WINDOW)
            {
                if (self.initial || now_secs.saturating_sub(entry.time) >= MIN_AGE_SECS)
                    && self.eligible(entry)
                    && !self.queued.contains(&entry.txid)
                    && !ids.contains(&entry.txid)
                {
                    ids.push(entry.txid);
                    if ids.len() == limit {
                        break;
                    }
                }
            }
        }
        if now >= self.next_recovery {
            self.initial = false;
            self.next_recovery = now + recovery_delay();
        }
        if send {
            self.next_send =
                (!self.pending.is_empty() || self.request.is_some()).then(|| now + trickle_delay());
        }
        (empty_reply || !ids.is_empty()).then_some(ids)
    }
}

#[cfg(test)]
mod tests;
