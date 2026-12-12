//! Rebuild the dependency graph only after a real disconnect. The chain writer
//! stays serialized, but disk reads and script checks never hold the pool mutex.

use super::{
    build_mempool_entry, fluxnode_tx_collateral, Block, ChainParams, ChainState, Hash256, Mempool,
    MempoolErrorKind, MempoolPolicy, OutPoint, Transaction, ValidationFlags,
};
use crate::fee_estimator::{FeeEstimator, MempoolTxInfo};
use fluxd_storage::KeyValueStore;
use rayon::prelude::*;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

// The historical PoN window can disconnect thousands of blocks. Keep a
// bounded prefix in chain order so a child cannot crowd out its own parent.
const MAX_DISCONNECTED_BYTES: usize = 20_000_000;
const MAX_DISCONNECTED_TXS: usize = 50_000;
// Finish a small group even if cancelled just after a disconnect. Never
// publish a transaction whose validation did not complete at the new tip.
const REPLAY_BATCH: usize = 8;

#[derive(Default)]
struct Candidates {
    order: Vec<Hash256>,
    raw: HashMap<Hash256, Vec<u8>>,
    collaterals: HashMap<OutPoint, Vec<Hash256>>,
    bytes: usize,
}

impl Candidates {
    fn push(&mut self, tx: Transaction) -> Result<bool, String> {
        let txid = tx.txid().map_err(|err| err.to_string())?;
        if self.raw.contains_key(&txid) {
            return Ok(true);
        }
        let raw = tx.consensus_encode().map_err(|err| err.to_string())?;
        if self.order.len() >= MAX_DISCONNECTED_TXS
            || raw.len() > MAX_DISCONNECTED_BYTES - self.bytes
        {
            return Ok(false);
        }
        self.bytes += raw.len();
        if let Some(collateral) = fluxnode_tx_collateral(&tx) {
            self.collaterals
                .entry(collateral.clone())
                .or_default()
                .push(txid);
        }
        self.order.push(txid);
        self.raw.insert(txid, raw);
        Ok(true)
    }

    fn exclude_collateral(&mut self, collateral: &OutPoint) {
        if let Some(txids) = self.collaterals.remove(collateral) {
            for txid in txids {
                self.raw.remove(&txid);
            }
        }
    }
}

struct Candidate {
    txid: Hash256,
    tx: Transaction,
    raw: Vec<u8>,
    received: Option<u64>,
}

fn conflicts(pool: &Mempool, txid: &Hash256, tx: &Transaction) -> bool {
    pool.check_pre_verify_conflicts(txid, tx, false).is_err()
        || fluxnode_tx_collateral(tx).is_some_and(|out| pool.is_spent(out))
        || tx
            .vin
            .iter()
            .any(|input| pool.fluxnode_by_collateral.contains_key(&input.prevout))
}

pub(crate) struct Replay {
    pub survivors: Mutex<Mempool>,
    detached: Candidates,
}

impl Replay {
    pub fn begin(pool: &Mutex<Mempool>) -> Result<Self, String> {
        let mut live = pool.lock().map_err(|_| "mempool lock poisoned")?;
        let mut paused = Mempool::new(live.max_bytes);
        paused.reconciling = true;
        paused.revision = live.revision;
        let previous = std::mem::replace(&mut *live, paused);
        Ok(Self {
            survivors: Mutex::new(previous),
            detached: Candidates::default(),
        })
    }

    /// Disconnect retains flatfile locations. Read only successfully unwound
    /// blocks, oldest first, and skip coinbase-only blocks without reading them.
    pub fn collect<S: KeyValueStore>(
        &mut self,
        cs: &ChainState<S>,
        disconnected: &[Hash256],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        for (i, hash) in disconnected.iter().rev().enumerate() {
            if i > 0 && cancelled() {
                break;
            }
            cs.store().check_health().map_err(|err| err.to_string())?;
            let index = cs
                .block_index_entry(hash)
                .map_err(|err| err.to_string())?
                .ok_or("missing disconnected block index")?;
            if index.tx_count <= 1 {
                continue;
            }
            let bytes = cs.read_block(index.block).map_err(|err| err.to_string())?;
            let block = Block::consensus_decode(&bytes).map_err(|err| err.to_string())?;
            if block.header.hash() != *hash {
                return Err("disconnected block hash mismatch".to_string());
            }
            for tx in block.transactions.into_iter().skip(1) {
                if self.detached.order.len() >= REPLAY_BATCH && cancelled() {
                    return Ok(());
                }
                if !self.detached.push(tx)? {
                    log_warn!(
                        "Reorg transaction recovery limit reached, retaining {} transactions",
                        self.detached.order.len()
                    );
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// No txindex is needed. Only keep exclusions for transactions we might
    /// replay, even when the winning branch contains many more transactions.
    pub fn connected(&mut self, block: &Block, txids: &[Hash256]) {
        for (tx, txid) in block.transactions.iter().zip(txids) {
            self.detached.raw.remove(txid);
            if let Some(collateral) = fluxnode_tx_collateral(tx) {
                self.detached.exclude_collateral(collateral);
            }
            for input in &tx.vin {
                self.detached.exclude_collateral(&input.prevout);
            }
        }
    }

    /// A rejected trial restored the exact tip from before this replay.
    /// No provisional block touched the private graph. Keep all residents
    /// even if shutdown arrived during the final restoration commit.
    pub fn restore(self, pool: &Mutex<Mempool>) -> Result<(), String> {
        let old = self
            .survivors
            .into_inner()
            .map_err(|_| "mempool lock poisoned")?;
        Self::publish(pool, old)
    }

    /// Without the complete set of confirmations even a previously valid
    /// resident could be mined or conflicted. Release the admission pause
    /// without exposing that stale graph or attempting further chain reads.
    pub fn abort(
        self,
        pool: &Mutex<Mempool>,
        estimator: &Mutex<FeeEstimator>,
    ) -> Result<(), String> {
        let old = self
            .survivors
            .into_inner()
            .map_err(|_| "mempool lock poisoned")?;
        if let Ok(mut estimator) = estimator.lock() {
            for txid in old.entries.keys() {
                estimator.remove_transaction(txid);
            }
        }
        let mut empty = Mempool::new(old.max_bytes);
        empty.prioritisations = old.prioritisations;
        Self::publish(pool, empty)
    }

    pub fn finish<S: KeyValueStore>(
        self,
        cs: &ChainState<S>,
        pool: &Mutex<Mempool>,
        estimator: &Mutex<FeeEstimator>,
        params: &ChainParams,
        flags: &ValidationFlags,
        policy: &MempoolPolicy,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if let Err(err) = cs.store().check_health() {
            self.abort(pool, estimator)?;
            return Err(format!("mempool revalidation failed: {err}"));
        }
        let mut old = self
            .survivors
            .into_inner()
            .map_err(|_| "mempool lock poisoned")?;
        let mut internal_error = None;
        let mut detached = self.detached;
        let mut order = detached.order;
        let resident = old.map_topological(|entry| entry.txid);
        let mut recovered = Vec::new();
        order.extend(
            resident
                .iter()
                .filter(|txid| !detached.raw.contains_key(*txid)),
        );

        // Only the private working set may temporarily exceed the configured
        // size, by at most the detached budget. Trim once, including descendants,
        // instead of repeatedly scanning a full pool for each recovered tx.
        let mut next = Mempool::new(0);
        next.prioritisations = std::mem::take(&mut old.prioritisations);
        let max_bytes = old.max_bytes;
        let mut entries = std::mem::take(&mut old.entries);
        // Release the obsolete graph, orphan cache and spend indexes before
        // constructing their replacements.
        drop(old);
        drop(detached.collaterals);
        let mut order = order.into_iter().enumerate().peekable();
        let mut work: Vec<Candidate> = Vec::with_capacity(REPLAY_BATCH);
        'replay: while order.peek().is_some() {
            while let Some(&(i, txid)) = order.peek() {
                if i >= REPLAY_BATCH && cancelled() {
                    break 'replay;
                }
                if let Err(err) = cs.store().check_health() {
                    internal_error = Some(err.to_string());
                    break 'replay;
                }
                // Validate independent residents together. Stop before a
                // child so it sees its accepted parent. Keep detached entries
                // serial so free-relay charges always follow chain order.
                if !work.is_empty()
                    && entries.get(&txid).is_none_or(|entry| {
                        entry
                            .tx
                            .vin
                            .iter()
                            .any(|input| work.iter().any(|job| job.txid == input.prevout.hash))
                    })
                {
                    break;
                }
                order.next();
                let (tx, raw, received) = if let Some(entry) = entries.remove(&txid) {
                    (entry.tx, entry.raw, Some(entry.time))
                } else if let Some(raw) = detached.raw.remove(&txid) {
                    let Ok(tx) = Transaction::consensus_decode(&raw) else {
                        continue;
                    };
                    (tx, raw, None)
                } else {
                    continue;
                };
                if (max_bytes > 0 && raw.len() > max_bytes) || conflicts(&next, &txid, &tx) {
                    continue;
                }
                work.push(Candidate {
                    txid,
                    tx,
                    raw,
                    received,
                });
                if received.is_none() || work.len() == REPLAY_BATCH {
                    break;
                }
            }

            // Recompute all parents from final UTXOs and accepted prevouts.
            // Indexed parallel collection preserves the topological order.
            let validate = |job: Candidate| {
                cs.store().check_health().map_err(|err| err.to_string())?;
                let prevouts = next.prevouts_for_tx(&job.tx);
                let result = build_mempool_entry(
                    cs,
                    &prevouts,
                    params,
                    flags,
                    policy,
                    job.tx,
                    job.raw,
                    job.received.is_none(),
                );
                match result {
                    Ok(validated) => Ok(Some((validated.entry, job.received))),
                    Err(err) if err.kind == MempoolErrorKind::Internal => Err(err.message),
                    Err(_) => Ok(None),
                }
            };
            let parallel = work.len() > 1;
            let results: Vec<_> = if parallel {
                work.par_drain(..).map(validate).collect()
            } else {
                work.drain(..).map(validate).collect()
            };
            for result in results {
                let (mut entry, received) = match result {
                    Ok(Some(pair)) => pair,
                    Ok(None) => continue,
                    Err(err) => {
                        internal_error = Some(err);
                        break 'replay;
                    }
                };
                let txid = entry.txid;
                if parallel && conflicts(&next, &txid, &entry.tx) {
                    continue;
                }
                if let Some(time) = received {
                    entry.time = time;
                }
                // Only the writer inserts entries, enforcing package limits
                // even when several validated children share one parent.
                if next.insert_inner(entry, false).is_ok() && received.is_none() {
                    recovered.push(txid);
                }
            }
        }
        next.max_bytes = max_bytes;
        if next.max_bytes > 0 && next.bytes() > next.max_bytes {
            next.evict_to_fit();
        }
        let current_estimate = internal_error.is_none() && crate::current_fee_estimate(cs);
        if let Ok(mut estimator) = estimator.lock() {
            for txid in &resident {
                if next.get(txid).is_none_or(|entry| !entry.parents.is_empty()) {
                    estimator.remove_transaction(txid);
                }
            }
            for entry in recovered.iter().filter_map(|txid| next.get(txid)) {
                estimator.process_transaction(
                    MempoolTxInfo {
                        txid: entry.txid,
                        height: entry.height.max(0) as u32,
                        fee: entry.fee,
                        size: entry.size(),
                        starting_priority: entry.starting_priority(),
                        was_clear_at_entry: entry.was_clear_at_entry,
                    },
                    current_estimate,
                );
            }
        }
        Self::publish(pool, next)?;
        if let Some(err) = internal_error {
            return Err(format!("mempool revalidation failed: {err}"));
        }
        Ok(())
    }

    fn publish(pool: &Mutex<Mempool>, mut next: Mempool) -> Result<(), String> {
        // Discard stale orphan and reject caches along with the old indexes.
        // Keep priority changes made while the rebuild was in progress.
        let mut live = pool.lock().map_err(|_| "mempool lock poisoned")?;
        for (txid, delta) in live.prioritisations.drain() {
            next.prioritise_transaction(txid, delta.priority_delta, delta.fee_delta);
        }
        next.revision = live.revision.saturating_add(1);
        next.last_reorg = Some(Instant::now());
        *live = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chain_params, tests::build_coinbase_tx, Network};

    #[test]
    fn reorg_candidate_budget_deduplicates_before_charging_and_accepts_exact_limits() {
        let params = chain_params(Network::Regtest);
        let mut tx = build_coinbase_tx(1, &params, vec![0x51]);
        tx.vin[0].prevout = OutPoint {
            hash: [7; 32],
            index: 0,
        };
        let mut candidates = Candidates {
            bytes: MAX_DISCONNECTED_BYTES - tx.consensus_encode().unwrap().len(),
            ..Default::default()
        };
        assert!(candidates.push(tx.clone()).unwrap());
        assert!(candidates.push(tx.clone()).unwrap());
        assert_eq!(candidates.bytes, MAX_DISCONNECTED_BYTES);
        assert_eq!(candidates.order.len(), 1);
        tx.vin[0].prevout.index = 1;
        assert!(!candidates.push(tx.clone()).unwrap());
        candidates.bytes = 0;
        candidates.order.resize(MAX_DISCONNECTED_TXS - 1, [0; 32]);
        assert!(candidates.push(tx.clone()).unwrap());
        tx.vin[0].prevout.index = 2;
        assert!(!candidates.push(tx).unwrap());
        assert_eq!(candidates.order.len(), MAX_DISCONNECTED_TXS);
    }
}
