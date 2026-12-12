//! The sync loop, verified download pipeline and submitblock share one
//! activation path. Only candidates with locally recoverable bodies count.

use crate::fee_estimator::FeeEstimator;
use crate::mempool::{reorg::Replay, Mempool, MempoolPolicy};
use crate::{
    current_fee_estimate, find_common_ancestor, hash256_to_hex, header_descends_from,
    purge_mempool_for_connected_block, zmq, zmq_publisher,
};
use fluxd_chainstate::index::{ChainTip, HeaderEntry};
use fluxd_chainstate::state::{BlockFailureClass, ChainState, ChainStateError, REORG_FALLBACK};
use fluxd_chainstate::validation::{validate_block_with_txids_and_size, ValidationFlags};
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_storage::{Column, KeyValueStore, WriteBatch};
use std::sync::{Arc, Mutex};

const HEADER_WINDOW: i32 = 256;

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
    original: Vec<Hash256>,
    winner: ChainTip,
}

enum Connection<'a> {
    // Defer irreversible pool, estimator and notification effects until a
    // competing chain has more work. Until then, keep the original as fallback.
    Trial,
    Restore,
    Apply(Option<&'a mut Replay>),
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
            if cancelled() {
                return Ok(Outcome::default());
            }
            if !self
                .chainstate
                .has_unconnected_block(&hash)
                .map_err(|err| err.to_string())?
                && self
                    .chainstate
                    .retained_block_location(&hash)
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
        if cancelled() {
            return Ok(Outcome::default());
        }
        cs.store().check_health().map_err(|err| err.to_string())?;
        let Some(tip) = cs.best_block().map_err(|err| err.to_string())? else {
            return Ok(Outcome::default());
        };
        let original = self.saved_tip()?;
        let saved = original
            .as_ref()
            .filter(|old| old.hash != tip.hash && old.chainwork >= tip.chainwork);
        if original.is_some() && saved.is_none() {
            // Restart after a winning or restoring commit, possibly part
            // way through the batched release of retained undo.
            cs.finish_reorg().map_err(|err| err.to_string())?;
        }
        let Some(header) = cs
            .best_header()
            .map_err(|err| err.to_string())?
            .or_else(|| original.clone())
        else {
            return Ok(Outcome::default());
        };
        if header.hash == tip.hash && original.is_none() {
            return Ok(Outcome::default());
        }
        let mut outcome = self.activate(&tip, &header, saved, cancelled)?;
        if let Some(saved) = saved.filter(|saved| saved.hash != header.hash && !cancelled()) {
            let now = self.active_tip()?;
            if now.hash != saved.hash && now.chainwork <= saved.chainwork {
                // The previous attempt stopped between commits and its
                // replacement is invalid, failed, or missing a body.
                let restored = self.activate(&now, saved, Some(saved), cancelled)?;
                outcome.disconnected |= restored.disconnected;
            }
        }
        // A resumed direct extension can complete an earlier disconnect.
        // Publish the change from the original tip only once it is final.
        if cs
            .reorg_fallback()
            .map_err(|err| err.to_string())?
            .is_none()
        {
            self.publish_tip(
                original.as_ref().unwrap_or(&tip),
                outcome.disconnected || original.is_some(),
            )?;
        }
        Ok(outcome)
    }

    fn saved_tip(&self) -> Result<Option<ChainTip>, String> {
        let cs = self.chainstate;
        let Some(hash) = cs.reorg_fallback().map_err(|err| err.to_string())? else {
            return Ok(None);
        };
        let entry = cs
            .header_entry(&hash)
            .map_err(|err| err.to_string())?
            .ok_or("missing reorg fallback header")?;
        if entry.is_failed() {
            return Err("invalid reorg fallback header".into());
        }
        Ok(Some(ChainTip {
            hash,
            height: entry.height,
            chainwork: entry.chainwork,
        }))
    }

    fn activate(
        &self,
        tip: &ChainTip,
        header: &ChainTip,
        saved: Option<&ChainTip>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Outcome, String> {
        let cs = self.chainstate;
        let fallback = saved.unwrap_or(tip);
        if header.chainwork <= fallback.chainwork && header.hash != fallback.hash {
            return Ok(Outcome::default());
        }
        if saved.is_none() && header_descends_from(cs, header.hash, tip.hash, tip.height)? {
            return self.connect_stored(
                tip.hash,
                tip.height,
                header,
                Connection::Apply(None),
                saved,
                cancelled,
            );
        }
        let Some(fork) = self.plan(tip, header, fallback, cancelled)? else {
            return Ok(Outcome::default());
        };
        if cancelled() {
            return Ok(Outcome::default());
        }

        let mut disconnected = false;
        let unwind = self.disconnect_to(
            fork.ancestor_hash,
            fork.ancestor_height,
            fallback,
            &mut disconnected,
            cancelled,
        );
        if !disconnected && tip.hash != fork.ancestor_hash {
            return unwind.map(|()| Outcome::default());
        }

        let mut replay = Replay::begin(self.mempool)?;
        // From here through publication there must be no early error return.
        // The final tip can be the ancestor, part of either fork, or the winner.
        let trial = unwind.and_then(|()| {
            if cancelled() {
                return Ok(Outcome::default());
            }
            let outcome = self.connect_stored(
                fork.ancestor_hash,
                fork.ancestor_height,
                &fork.winner,
                if fork.winner.hash == fallback.hash {
                    Connection::Restore
                } else {
                    Connection::Trial
                },
                Some(fallback),
                cancelled,
            )?;
            if outcome.rejection.is_some() {
                self.restore(fallback, &mut disconnected, cancelled)?;
            }
            Ok(outcome)
        });
        // Account for visible writes even when the backend returned an error.
        // Never purge a resident for a trial block that we just rolled back.
        let prefix = self.reconcile_prefix(&fork, fallback, &mut replay, trial.is_ok(), cancelled);
        let complete = matches!(prefix, Ok(Some(_)));
        let unchanged = matches!(&prefix, Ok(Some(now)) if saved.is_none() && now.hash == tip.hash);
        let result = trial.and_then(|outcome| {
            let Some(now) = prefix? else {
                return Ok(outcome);
            };
            if now.hash == fallback.hash || now.chainwork > fallback.chainwork {
                // Replay has consumed even the earliest bodies in lite mode.
                cs.finish_reorg().map_err(|err| err.to_string())?;
            }
            if now.hash != fork.winner.hash || outcome.rejection.is_some() {
                return Ok(outcome);
            }
            self.connect_stored(
                now.hash,
                now.height,
                header,
                Connection::Apply(Some(&mut replay)),
                None,
                cancelled,
            )
        });
        let reconciled = if unchanged {
            replay.restore(self.mempool)
        } else if complete {
            replay.finish(
                cs,
                self.mempool,
                self.fee_estimator,
                self.params,
                self.flags,
                self.policy,
                cancelled,
            )
        } else {
            replay.abort(self.mempool, self.fee_estimator)
        };
        let mut outcome = result?;
        reconciled?;
        outcome.disconnected = disconnected;
        Ok(outcome)
    }

    fn active_tip(&self) -> Result<ChainTip, String> {
        self.chainstate
            .store()
            .check_health()
            .map_err(|err| err.to_string())?;
        self.chainstate
            .best_block()
            .map_err(|err| err.to_string())?
            .ok_or_else(|| "missing active tip during reorg".into())
    }

    fn publish_tip(&self, tip: &ChainTip, disconnected: bool) -> Result<(), String> {
        let new_tip = self.active_tip()?;
        if new_tip.hash == tip.hash {
            return Ok(());
        }
        if disconnected
            && !header_descends_from(self.chainstate, new_tip.hash, tip.hash, tip.height)?
        {
            if let Some(zmq) = zmq_publisher() {
                let (hash, height) = find_common_ancestor(
                    self.chainstate,
                    tip.hash,
                    tip.height,
                    new_tip.hash,
                    new_tip.height,
                )?;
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
                "Reorg changed active tip from {} to {} ({})",
                tip.height,
                new_tip.height,
                hash256_to_hex(&new_tip.hash)
            );
        }
        crate::notify_new_block();
        if new_tip.chainwork > tip.chainwork
            && self
                .chainstate
                .best_header()
                .map_err(|err| err.to_string())?
                .is_some_and(|header| header.height.saturating_sub(new_tip.height) <= 2)
        {
            crate::announce_new_block(new_tip.hash);
        }
        Ok(())
    }

    fn restore(
        &self,
        fallback: &ChainTip,
        disconnected: &mut bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if cancelled() {
            return Ok(());
        }
        // A restart can leave the current attempt rooted part way along
        // either branch. Roll back to the original fork, even at equal work.
        let tip = self.active_tip()?;
        let (hash, height) = find_common_ancestor(
            self.chainstate,
            tip.hash,
            tip.height,
            fallback.hash,
            fallback.height,
        )?;
        self.disconnect_to(hash, height, fallback, disconnected, cancelled)?;
        self.connect_stored(
            hash,
            height,
            fallback,
            Connection::Restore,
            Some(fallback),
            cancelled,
        )?;
        Ok(())
    }

    fn reconcile_prefix(
        &self,
        fork: &Fork,
        original: &ChainTip,
        replay: &mut Replay,
        notify: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<ChainTip>, String> {
        let cs = self.chainstate;
        let now = self.active_tip()?;
        let (_, common) =
            find_common_ancestor(cs, original.hash, original.height, now.hash, now.height)?;
        let detached =
            usize::try_from(original.height - common).map_err(|_| "invalid reorg replay depth")?;
        let hashes = fork
            .original
            .get(..detached)
            .ok_or("unplanned reorg replay depth")?;
        replay.collect(cs, hashes, cancelled)?;
        // Interrupted trials still rebuild against the visible UTXOs. Do
        // not treat any provisional block as mined or notify subscribers.
        if now.chainwork <= original.chainwork {
            return Ok(Some(now));
        }
        // Stream the committed prefix back from disk. Keeping all candidate
        // bodies in memory could take gigabytes during the extended PoN window.
        for height in common + 1..=now.height {
            if height > common + 1 && cancelled() {
                return Ok(None);
            }
            cs.store().check_health().map_err(|err| err.to_string())?;
            let hash = cs
                .height_hash(height)
                .map_err(|err| err.to_string())?
                .ok_or("missing applied header during reorg")?;
            let location = cs
                .block_location(&hash)
                .map_err(|err| err.to_string())?
                .ok_or("missing applied block during reorg")?;
            let bytes = cs.read_block(location).map_err(|err| err.to_string())?;
            let block = Block::consensus_decode(&bytes).map_err(|err| err.to_string())?;
            if block.header.hash() != hash {
                return Err("applied block hash mismatch during reorg".into());
            }
            let txids = block
                .transactions
                .iter()
                .map(|tx| tx.txid())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| err.to_string())?;
            self.apply_block(Some(replay), height, &block, &txids)?;
            if notify {
                Self::notify_block(hash, height, &block, &txids, &bytes);
            }
        }
        Ok(Some(now))
    }

    fn disconnect_to(
        &self,
        ancestor: Hash256,
        height: i32,
        fallback: &ChainTip,
        disconnected: &mut bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        let cs = self.chainstate;
        while !cancelled() {
            let tip = self.active_tip()?;
            if tip.hash == ancestor {
                break;
            }
            if tip.height <= height || tip.chainwork > fallback.chainwork {
                return Err("unexpected active branch during reorg recovery".into());
            }
            let mut batch = cs
                .disconnect_block(&tip.hash)
                .map_err(|err| err.to_string())?;
            if !*disconnected {
                batch.put(Column::Meta, REORG_FALLBACK, fallback.hash);
            }
            let commit = cs.commit_batch(batch);
            // A backend or post-publication prune can report an error after
            // applying the batch. Count that disconnect exactly once.
            if commit.is_ok()
                || cs
                    .best_block()
                    .is_ok_and(|now| now.is_some_and(|now| now.hash != tip.hash))
            {
                *disconnected = true;
            }
            commit.map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn plan(
        &self,
        best_block: &ChainTip,
        best_header: &ChainTip,
        fallback: &ChainTip,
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

        // Measure the actual reorganization against the branch that was
        // active before the first disconnect. An unfinished trial can be
        // longer, or have crossed the end of the extended PoN window.
        let floor = if best_block.hash == fallback.hash {
            ancestor_height
        } else {
            let (_, saved_fork) = find_common_ancestor(
                chainstate,
                best_block.hash,
                best_block.height,
                fallback.hash,
                fallback.height,
            )?;
            ancestor_height.min(saved_fork)
        };
        if chainstate
            .snapshot_base()
            .map_err(|err| err.to_string())?
            .is_some_and(|(height, _)| floor < height)
        {
            log_warn!("Reorg requires history before the snapshot base. Full replay is required.");
            return Ok(None);
        }
        let reorg_depth = i64::from(fallback.height) - i64::from(floor);
        if reorg_depth >= fluxd_consensus::constants::max_reorg_depth(i64::from(fallback.height)) {
            log_warn!(
                "Refusing reorg deeper than max_reorg_depth (depth={} tip={} ancestor={})",
                reorg_depth,
                fallback.height,
                floor
            );
            return Ok(None);
        }

        // Never unwind past a verified checkpoint on the active chain.
        for checkpoint in params.checkpoints.iter().rev() {
            if checkpoint.height <= fallback.height {
                if let Some(hash_at_cp) = chainstate
                    .header_ancestor_hash(&fallback.hash, checkpoint.height)
                    .map_err(|err| err.to_string())?
                {
                    if hash_at_cp == checkpoint.hash {
                        if floor < checkpoint.height {
                            log_warn!(
                                "Refusing reorg past checkpoint height {} (ancestor={})",
                                checkpoint.height,
                                floor
                            );
                            return Ok(None);
                        }
                        break;
                    }
                }
            }
        }

        // Only the prefix ending at the first superior-work block needs
        // bodies. Check it first, before touching any active undo records.
        let mut winner = None;
        self.walk_headers(
            ancestor_hash,
            ancestor_height,
            best_header,
            cancelled,
            |hash, entry| {
                if entry.is_failed() {
                    self.discard(&hash, true, &fallback.hash)?;
                    return Ok(false);
                }
                if !chainstate
                    .has_unconnected_block(&hash)
                    .map_err(|err| err.to_string())?
                    && (!entry.has_block()
                        || chainstate
                            .retained_block_location(&hash)
                            .map_err(|err| err.to_string())?
                            .is_none())
                {
                    return Ok(false);
                }
                if entry.chainwork > fallback.chainwork || hash == fallback.hash {
                    winner = Some(ChainTip {
                        hash,
                        height: entry.height,
                        chainwork: entry.chainwork,
                    });
                    return Ok(false);
                }
                Ok(true)
            },
        )?;
        let Some(winner) = winner else {
            return Ok(None);
        };

        // Check the entire path back, including any already committed trial
        // prefix. Only keep the bounded original branch in memory.
        let mut hash = best_block.hash;
        for height in (floor + 1..=best_block.height).rev() {
            if height == ancestor_height && hash != ancestor_hash {
                return Err("invalid trial ancestor".into());
            }
            if cancelled()
                || chainstate
                    .retained_block_location(&hash)
                    .map_err(|err| err.to_string())?
                    .is_none()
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
            hash = entry.prev_hash;
        }
        if floor == ancestor_height && hash != ancestor_hash {
            return Err("invalid common ancestor".into());
        }
        let mut original = Vec::new();
        let mut saved_hash = fallback.hash;
        for height in (floor + 1..=fallback.height).rev() {
            if cancelled()
                || chainstate
                    .retained_block_location(&saved_hash)
                    .map_err(|err| err.to_string())?
                    .is_none()
            {
                return Ok(None);
            }
            let entry = chainstate
                .header_entry(&saved_hash)
                .map_err(|err| err.to_string())?
                .filter(|entry| entry.height == height && !entry.is_failed() && entry.has_block())
                .ok_or("invalid original branch while checking reorg bodies")?;
            original.push(saved_hash);
            saved_hash = entry.prev_hash;
        }
        if saved_hash != hash {
            return Err("invalid reorg fallback ancestor".into());
        }

        Ok(Some(Fork {
            ancestor_hash,
            ancestor_height,
            original,
            winner,
        }))
    }

    // Select the next window by skip pointer, then verify every link in
    // that window. Start with one header so a missing fork root is cheap
    // even when the advertised tip is millions of headers ahead.
    fn walk_headers(
        &self,
        mut parent: Hash256,
        mut height: i32,
        target: &ChainTip,
        cancelled: &dyn Fn() -> bool,
        mut visit: impl FnMut(Hash256, HeaderEntry) -> Result<bool, String>,
    ) -> Result<(), String> {
        let cs = self.chainstate;
        let mut window = Vec::new();
        let mut size = 1;
        while height < target.height && !cancelled() {
            let end = height.saturating_add(size).min(target.height);
            let mut hash = cs
                .header_ancestor_hash(&target.hash, end)
                .map_err(|err| err.to_string())?
                .ok_or("missing competing header")?;
            for h in (height + 1..=end).rev() {
                if cancelled() {
                    return Ok(());
                }
                let entry = cs
                    .header_entry(&hash)
                    .map_err(|err| err.to_string())?
                    .filter(|entry| entry.height == h)
                    .ok_or("invalid competing branch")?;
                let prev = entry.prev_hash;
                window.push((hash, entry));
                hash = prev;
            }
            if hash != parent {
                return Err("competing branch does not link to its ancestor".into());
            }
            while let Some((hash, entry)) = window.pop() {
                if cancelled() || !visit(hash, entry)? {
                    return Ok(());
                }
                parent = hash;
            }
            height = end;
            size = (size * 16).min(HEADER_WINDOW);
        }
        Ok(())
    }

    fn connect_stored(
        &self,
        parent: Hash256,
        height: i32,
        target: &ChainTip,
        mut mode: Connection<'_>,
        saved: Option<&ChainTip>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Outcome, String> {
        let cs = self.chainstate;
        let mut outcome = Outcome::default();
        self.walk_headers(parent, height, target, cancelled, |hash, entry| {
            cs.store().check_health().map_err(|err| err.to_string())?;
            let fallback = saved.map_or(entry.prev_hash, |tip| tip.hash);
            if entry.is_failed() {
                if matches!(mode, Connection::Restore) {
                    return Err("invalid header on original branch".into());
                }
                self.discard(&hash, true, &fallback)?;
                outcome.rejection = Some("header previously marked invalid".into());
                return Ok(false);
            }
            // Prefer the validated flatfile over any subsequently staged
            // duplicate, especially when restoring a former active chain.
            let location = if entry.has_block() {
                cs.retained_block_location(&hash)
                    .map_err(|err| err.to_string())?
            } else {
                None
            };
            let bytes = if let Some(location) = location {
                cs.read_block(location).map_err(|err| err.to_string())?
            } else if matches!(mode, Connection::Restore) {
                return Err("missing original block during reorg recovery".into());
            } else if let Some(bytes) = cs
                .unconnected_block_bytes(&hash)
                .map_err(|err| err.to_string())?
            {
                bytes
            } else if matches!(mode, Connection::Trial) {
                return Err("missing staged block during reorg".into());
            } else {
                return Ok(false);
            };
            let staged = location.is_none()
                || cs
                    .has_unconnected_block(&hash)
                    .map_err(|err| err.to_string())?;
            let block = match Block::consensus_decode(&bytes) {
                Ok(block) if block.header.hash() == hash => block,
                _ if location.is_some() => return Err("invalid stored flatfile block".into()),
                _ => {
                    self.discard(&hash, false, &fallback)?;
                    outcome.rejection = Some("Block decode failed".into());
                    return Ok(false);
                }
            };
            let prepared = validate_block_with_txids_and_size(
                &block,
                entry.height,
                &self.params.consensus,
                self.flags,
                Some(u32::try_from(bytes.len()).unwrap_or(u32::MAX)),
            )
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
                    self.discard(&hash, class.is_poisoning(), &fallback)?;
                    outcome.rejection = Some(err.to_string());
                    return Ok(false);
                }
            };
            if staged {
                cs.delete_unconnected_block(&mut batch, &hash);
            }
            if saved.is_some_and(|tip| hash == tip.hash)
                && cs
                    .best_header()
                    .map_err(|err| err.to_string())?
                    .is_none_or(|best| best.chainwork <= entry.chainwork)
            {
                cs.stage_reorg_header(&mut batch, &hash)
                    .map_err(|err| err.to_string())?;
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
            if let Connection::Apply(replay) = &mut mode {
                self.apply_block(replay.as_deref_mut(), entry.height, &block, &txids)?;
                commit.map_err(|err| err.to_string())?;
                Self::notify_block(hash, entry.height, &block, &txids, &bytes);
            } else {
                commit.map_err(|err| err.to_string())?;
            }
            Ok(true)
        })?;
        Ok(outcome)
    }

    fn apply_block(
        &self,
        replay: Option<&mut Replay>,
        height: i32,
        block: &Block,
        txids: &[Hash256],
    ) -> Result<(), String> {
        let pool = if let Some(replay) = replay {
            replay.connected(block, txids);
            &replay.survivors
        } else {
            self.mempool
        };
        let purge = purge_mempool_for_connected_block(pool, height, block, txids)?;
        if !purge.removed_txids.is_empty() || !purge.mined_entries.is_empty() {
            let current_estimate = current_fee_estimate(self.chainstate);
            if let Ok(mut estimator) = self.fee_estimator.lock() {
                for txid in &purge.removed_txids {
                    estimator.remove_transaction(txid);
                }
                estimator.process_block(
                    height.max(0) as u32,
                    &purge.mined_entries,
                    current_estimate,
                );
            }
        }
        Ok(())
    }

    fn notify_block(hash: Hash256, height: i32, block: &Block, txids: &[Hash256], bytes: &[u8]) {
        if let Some(zmq) = zmq_publisher() {
            zmq.notify_block_committed(&hash, height, Some(bytes));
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

    fn discard(&self, hash: &Hash256, poison: bool, fallback: &Hash256) -> Result<(), String> {
        let mut batch = WriteBatch::new();
        self.chainstate.delete_unconnected_block(&mut batch, hash);
        if poison {
            self.chainstate
                .mark_header_failed(&mut batch, hash)
                .map_err(|err| err.to_string())?;
            self.chainstate
                .stage_reorg_header(&mut batch, fallback)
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
                        .retained_block_location(hash)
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
