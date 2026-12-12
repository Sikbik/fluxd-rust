//! The sync loop, verified download pipeline and submitblock share one
//! activation path. Only candidates with locally recoverable bodies count.

use crate::fee_estimator::FeeEstimator;
use crate::mempool::{reorg::Replay, Mempool, MempoolPolicy};
use crate::{
    collect_missing_blocks, current_fee_estimate, find_common_ancestor, hash256_to_hex,
    header_descends_from, purge_mempool_for_connected_block, zmq, zmq_publisher,
};
use fluxd_chainstate::index::ChainTip;
use fluxd_chainstate::state::{BlockFailureClass, ChainState, ChainStateError};
use fluxd_chainstate::validation::{validate_block_with_txids, ValidationFlags};
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_storage::{KeyValueStore, WriteBatch};
use std::sync::{Arc, Mutex};

const MAX_CONNECT_PER_CALL: usize = 256;

pub(super) struct Activation<'a, S> {
    pub chainstate: &'a ChainState<S>,
    pub write_lock: &'a Mutex<()>,
    pub mempool: &'a Mutex<Mempool>,
    pub fee_estimator: &'a Mutex<FeeEstimator>,
    pub params: &'a ChainParams,
    pub flags: &'a ValidationFlags,
    pub policy: &'a MempoolPolicy,
}

#[derive(Default)]
pub(super) struct Outcome {
    pub disconnected: bool,
    pub rejection: Option<String>,
}

struct Fork {
    ancestor_hash: Hash256,
    ancestor_height: i32,
    active: Vec<Hash256>,
}

impl<S: KeyValueStore> Activation<'_, S> {
    pub fn stage_and_run(
        &self,
        hash: Hash256,
        bytes: &[u8],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Outcome, String> {
        // A verified sibling waiting in the pipeline may be discarded when
        // the pipeline returns. Only count blocks actually stored on disk.
        {
            let _writer = self.write_lock.lock().map_err(|_| "write lock poisoned")?;
            if !self
                .chainstate
                .has_unconnected_block(&hash)
                .map_err(|err| err.to_string())?
                && self
                    .chainstate
                    .block_location(&hash)
                    .map_err(|err| err.to_string())?
                    .is_none()
            {
                let mut batch = WriteBatch::new();
                self.chainstate
                    .store_unconnected_block_bytes(&mut batch, &hash, bytes);
                self.chainstate
                    .commit_batch(batch)
                    .map_err(|err| err.to_string())?;
            }
        }
        self.run(cancelled)
    }

    pub fn run(&self, cancelled: &dyn Fn() -> bool) -> Result<Outcome, String> {
        let cs = self.chainstate;
        let _writer = self.write_lock.lock().map_err(|_| "write lock poisoned")?;
        let Some(tip) = cs.best_block().map_err(|err| err.to_string())? else {
            return Ok(Outcome::default());
        };
        let Some(header) = cs.best_header().map_err(|err| err.to_string())? else {
            return Ok(Outcome::default());
        };
        if cancelled() || header.chainwork <= tip.chainwork {
            return Ok(Outcome::default());
        }
        if header_descends_from(cs, header.hash, tip.hash, tip.height)? {
            return self.connect_stored(None, cancelled);
        }
        let Some(fork) = self.plan(&tip, &header, cancelled)? else {
            return Ok(Outcome::default());
        };
        if cancelled() {
            return Ok(Outcome::default());
        }

        let mut disconnected = 0;
        let unwind = self.disconnect(&fork, &mut disconnected, cancelled);
        if disconnected == 0 {
            return unwind.map(|()| Outcome::default());
        }

        let mut replay = Replay::begin(self.mempool)?;
        // From here through publication there must be no early error return.
        // The final tip can be the ancestor, part of either fork, or the winner.
        let collected = replay.collect(cs, &fork.active[..disconnected]);
        let result = unwind.and(collected).and_then(|()| {
            if disconnected == fork.active.len() {
                self.connect_stored(Some(&mut replay), cancelled)
            } else {
                Ok(Outcome::default())
            }
        });
        let reconciled = replay.finish(
            cs,
            self.mempool,
            self.fee_estimator,
            self.params,
            self.flags,
            self.policy,
        );
        if let Ok(Some(new_tip)) = cs.best_block() {
            if let Some(zmq) = zmq_publisher() {
                let (hash, height) = if disconnected == fork.active.len() {
                    (fork.ancestor_hash, fork.ancestor_height)
                } else {
                    (new_tip.hash, new_tip.height)
                };
                zmq.notify_chain_reorg(
                    &tip.hash,
                    tip.height,
                    &new_tip.hash,
                    new_tip.height,
                    &hash,
                    height,
                );
            }
            log_info!(
                "Reorg disconnected {disconnected} block(s), active tip {} ({})",
                new_tip.height,
                hash256_to_hex(&new_tip.hash)
            );
        }
        let mut outcome = result?;
        reconciled?;
        outcome.disconnected = true;
        Ok(outcome)
    }

    fn disconnect(
        &self,
        fork: &Fork,
        disconnected: &mut usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        let cs = self.chainstate;
        for hash in &fork.active {
            if cancelled() {
                break;
            }
            let batch = cs.disconnect_block(hash).map_err(|err| err.to_string())?;
            let commit = cs.commit_batch(batch);
            // A backend or post-publication prune can report an error after
            // applying the batch. Count that disconnect exactly once.
            if commit.is_ok()
                || cs
                    .best_block()
                    .is_ok_and(|now| now.is_some_and(|tip| tip.hash != *hash))
            {
                *disconnected += 1;
            }
            commit.map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn plan(
        &self,
        best_block: &ChainTip,
        best_header: &ChainTip,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Fork>, String> {
        let chainstate = self.chainstate;
        let params = &self.params.consensus;
        let (ancestor_hash, ancestor_height) = find_common_ancestor(
            chainstate,
            best_header.hash,
            best_header.height,
            best_block.hash,
            best_block.height,
        )?;

        if chainstate
            .snapshot_base()
            .map_err(|err| err.to_string())?
            .is_some_and(|(height, _)| ancestor_height < height)
        {
            log_warn!("Reorg requires history before the snapshot base. Full replay is required.");
            return Ok(None);
        }
        let reorg_depth = (best_block.height as i64).saturating_sub(ancestor_height as i64);
        if reorg_depth >= fluxd_consensus::constants::max_reorg_depth(best_block.height as i64) {
            log_warn!(
                "Refusing reorg deeper than max_reorg_depth (depth={} tip={} ancestor={})",
                reorg_depth,
                best_block.height,
                ancestor_height
            );
            return Ok(None);
        }

        // Never unwind past a verified checkpoint on the active chain.
        for checkpoint in params.checkpoints.iter().rev() {
            if checkpoint.height <= best_block.height {
                if let Some(hash_at_cp) = chainstate
                    .height_hash(checkpoint.height)
                    .map_err(|err| err.to_string())?
                {
                    if hash_at_cp == checkpoint.hash {
                        if ancestor_height < checkpoint.height {
                            log_warn!(
                                "Refusing reorg past checkpoint height {} (ancestor={})",
                                checkpoint.height,
                                ancestor_height
                            );
                            return Ok(None);
                        }
                        break;
                    }
                }
            }
        }

        // Verify undo data is available for every active block that would be disconnected before mutating tip.
        let mut active = Vec::new();
        let mut hash = best_block.hash;
        for height in (ancestor_height + 1..=best_block.height).rev() {
            if cancelled()
                || !chainstate
                    .has_block_undo(&hash)
                    .map_err(|err| err.to_string())?
            {
                return Ok(None);
            }
            let entry = chainstate
                .header_entry(&hash)
                .map_err(|err| err.to_string())?
                .filter(|entry| entry.height == height)
                .ok_or("invalid active branch while checking undo")?;
            active.push(hash);
            hash = entry.prev_hash;
        }
        if hash != ancestor_hash || active.is_empty() {
            return Err("invalid common ancestor".into());
        }

        // Walk backward with constant auxiliary space. Only the prefix ending
        // at the first block with superior work must have available bodies.
        let available = |hash: &Hash256, has_block: bool| -> Result<bool, String> {
            Ok(chainstate
                .has_unconnected_block(hash)
                .map_err(|err| err.to_string())?
                || (has_block
                    && chainstate
                        .block_location(hash)
                        .map_err(|err| err.to_string())?
                        .is_some()))
        };
        let mut hash = best_header.hash;
        let mut first_winning = None;
        for height in (ancestor_height + 1..=best_header.height).rev() {
            let entry = chainstate
                .header_entry(&hash)
                .map_err(|err| err.to_string())?
                .filter(|entry| entry.height == height)
                .ok_or("invalid competing branch")?;
            if cancelled() || entry.is_failed() {
                return Ok(None);
            }
            if entry.chainwork > best_block.chainwork {
                first_winning = Some((hash, entry.has_block()));
            } else if !available(&hash, entry.has_block())? {
                return Ok(None);
            }
            hash = entry.prev_hash;
        }
        let Some((winner, has_block)) = first_winning else {
            return Ok(None);
        };
        Ok(
            (hash == ancestor_hash && available(&winner, has_block)?).then_some(Fork {
                ancestor_hash,
                ancestor_height,
                active,
            }),
        )
    }

    fn connect_stored(
        &self,
        mut replay: Option<&mut Replay>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Outcome, String> {
        let cs = self.chainstate;
        let mut outcome = Outcome::default();
        for hash in collect_missing_blocks(cs, MAX_CONNECT_PER_CALL)? {
            if cancelled() {
                break;
            }
            let Some(entry) = cs.header_entry(&hash).map_err(|err| err.to_string())? else {
                break;
            };
            let (bytes, location) = if let Some(bytes) = cs
                .unconnected_block_bytes(&hash)
                .map_err(|err| err.to_string())?
            {
                (bytes, None)
            } else if let Some(location) =
                cs.block_location(&hash).map_err(|err| err.to_string())?
            {
                // A previously disconnected branch can win again. Its bodies
                // are already in the flatfiles, not in UnconnectedBlock.
                (
                    cs.read_block(location).map_err(|err| err.to_string())?,
                    Some(location),
                )
            } else {
                break;
            };
            let block = match Block::consensus_decode(&bytes) {
                Ok(block) if block.header.hash() == hash => block,
                _ if location.is_some() => return Err("invalid stored flatfile block".into()),
                _ => {
                    self.discard(&hash, false)?;
                    outcome.rejection = Some("Block decode failed".into());
                    break;
                }
            };
            let prepared =
                validate_block_with_txids(&block, entry.height, &self.params.consensus, self.flags)
                    .map_err(ChainStateError::from)
                    .and_then(|txids| {
                        let batch = cs.connect_block(
                            &block,
                            entry.height,
                            self.params,
                            self.flags,
                            true,
                            Some(&txids),
                            None,
                            Some(&bytes),
                            location,
                        )?;
                        Ok((batch, txids))
                    });
            let (mut batch, txids) = match prepared {
                Ok(prepared) => prepared,
                Err(err) => {
                    let class = err.failure_class();
                    if class == BlockFailureClass::LocalError || location.is_some() {
                        return Err(err.to_string());
                    }
                    self.discard(&hash, class.is_poisoning())?;
                    outcome.rejection = Some(err.to_string());
                    break;
                }
            };
            if location.is_none() {
                cs.delete_unconnected_block(&mut batch, &hash);
            }
            let commit = cs.commit_batch(batch);
            if let Err(err) = &commit {
                if !cs
                    .best_block()
                    .is_ok_and(|now| now.is_some_and(|tip| tip.hash == hash))
                {
                    return Err(err.to_string());
                }
            }
            let pool = if let Some(replay) = replay.as_deref_mut() {
                replay.connected(&block, &txids);
                &replay.survivors
            } else {
                self.mempool
            };
            let purge = purge_mempool_for_connected_block(pool, entry.height, &block, &txids)?;
            if !purge.removed_txids.is_empty() || !purge.mined_entries.is_empty() {
                let current_estimate = current_fee_estimate(cs);
                if let Ok(mut estimator) = self.fee_estimator.lock() {
                    for txid in &purge.removed_txids {
                        estimator.remove_transaction(txid);
                    }
                    estimator.process_block(
                        entry.height.max(0) as u32,
                        &purge.mined_entries,
                        current_estimate,
                    );
                }
            }
            commit.map_err(|err| err.to_string())?;
            if let Some(zmq) = zmq_publisher() {
                zmq.notify_block_committed(&hash, entry.height, Some(&bytes));
                if zmq.has_topic(zmq::ZmqTopic::HashTx) || zmq.has_topic(zmq::ZmqTopic::RawTx) {
                    for (tx, txid) in block.transactions.iter().zip(txids.iter()) {
                        let raw = if zmq.has_topic(zmq::ZmqTopic::RawTx) {
                            tx.consensus_encode().ok()
                        } else {
                            None
                        };
                        zmq.notify_tx(txid, raw.as_deref());
                    }
                }
            }
        }
        Ok(outcome)
    }

    fn discard(&self, hash: &Hash256, poison: bool) -> Result<(), String> {
        let mut batch = WriteBatch::new();
        self.chainstate.delete_unconnected_block(&mut batch, hash);
        if poison {
            self.chainstate
                .mark_header_failed(&mut batch, hash)
                .map_err(|err| err.to_string())?;
        }
        self.chainstate
            .commit_batch(batch)
            .map_err(|err| err.to_string())
    }
}

pub(super) struct Settings {
    pub policy: Arc<MempoolPolicy>,
    pub shutdown: tokio::sync::watch::Receiver<bool>,
}

impl Settings {
    pub fn cancelled(&self) -> bool {
        *self.shutdown.borrow() || self.shutdown.has_changed().is_err()
    }
}

/// The single sync loop awaits this worker before starting another connect
/// batch. A dropped future cancels queued work and stops the worker between
/// blocks. A worker that already published a disconnect must finish replay.
pub(super) async fn recover<S: KeyValueStore + 'static>(
    cs: &Arc<ChainState<S>>,
    write_lock: &Arc<Mutex<()>>,
    mempool: &Arc<Mutex<Mempool>>,
    fee_estimator: &Arc<Mutex<FeeEstimator>>,
    params: &Arc<ChainParams>,
    flags: &ValidationFlags,
    settings: &Arc<Settings>,
    max_fetch: usize,
) -> Result<Vec<Hash256>, String> {
    let cs = cs.clone();
    let write_lock = write_lock.clone();
    let mempool = mempool.clone();
    let fee_estimator = fee_estimator.clone();
    let params = params.clone();
    let flags = flags.clone();
    let settings = settings.clone();
    let (owner, _cancel_on_drop) = tokio::sync::oneshot::channel::<()>();
    let mut task = tokio::task::JoinSet::new();
    task.spawn_blocking(move || {
        let cancelled = || settings.cancelled() || owner.is_closed();
        let activation = Activation {
            chainstate: &cs,
            write_lock: &write_lock,
            mempool: &mempool,
            fee_estimator: &fee_estimator,
            params: &params,
            flags: &flags,
            policy: &settings.policy,
        };
        activation.run(&cancelled)?;
        if cancelled() {
            return Ok(Vec::new());
        }
        crate::collect_missing_blocks_filtered(&cs, max_fetch, false, |hash, has_block| {
            Ok(!cs
                .has_unconnected_block(hash)
                .map_err(|err| err.to_string())?
                && (!has_block
                    || cs
                        .block_location(hash)
                        .map_err(|err| err.to_string())?
                        .is_none()))
        })?
        .ok_or_else(|| "unexpected deferred download scan".to_string())
    });
    task.join_next()
        .await
        .ok_or("recovery task cancelled")?
        .map_err(|err| format!("recovery task failed: {err}"))?
}

#[cfg(test)]
mod tests;
