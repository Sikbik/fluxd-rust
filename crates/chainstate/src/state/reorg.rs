use super::*;

// Written with the first disconnect. A competing chain can need many more
// blocks than the original before it has more work. Keep both branches' files
// and every active undo row until rollback and prefix replay are finished.
pub const REORG_FALLBACK: &[u8] = b"reorg_fallback";

impl<S: KeyValueStore> ChainState<S> {
    /// The download cursor can legitimately lead the database. Only a
    /// selection reset or rejected batch invalidates that speculative lead.
    pub fn header_rewind_generation(&self) -> u64 {
        self.header_rewind_gen.load(AtomicOrdering::Acquire)
    }

    /// Register the node's nonblocking wakeup before starting header sync.
    pub fn on_header_rewind(&self, notify: impl Fn() + Send + Sync + 'static) {
        assert!(self.header_rewind_notify.set(Box::new(notify)).is_ok());
    }

    /// A queued batch can lose its parent between two unlocked reads.
    /// Never reset a new download generation for a stale batch's error.
    pub fn reject_header_download(&self, generation: u64) -> bool {
        if self
            .header_rewind_gen
            .compare_exchange(
                generation,
                generation.wrapping_add(1),
                AtomicOrdering::Release,
                AtomicOrdering::Relaxed,
            )
            .is_err()
        {
            return false;
        }
        self.wake_header_downloads();
        true
    }

    fn wake_header_downloads(&self) {
        if let Some(notify) = self.header_rewind_notify.get() {
            notify();
        }
    }

    pub(super) fn commit_header_rewind(&self, batch: WriteBatch) -> Result<(), ChainStateError> {
        let result = self.commit_batch(batch);
        // A write can be visible even if a later persistence step failed.
        self.header_rewind_gen.fetch_add(1, AtomicOrdering::Release);
        self.wake_header_downloads();
        result
    }

    /// A child may have been indexed before a later body invalidated one
    /// of its ancestors. Check the side path only when it would take the
    /// lead. Ordinary header sync extends the selected tip in constant time.
    pub(super) fn check_header_promotion(
        &self,
        candidate: &HeaderEntry,
        best: Option<(Hash256, primitive_types::U256)>,
        pending: &HashMap<Hash256, HeaderEntry>,
    ) -> Result<(), ChainStateError> {
        let mut hash = candidate.prev_hash;
        let mut height = candidate.height;
        while height > 0 {
            let entry = header_entry_with_pending(self, Some(pending), &hash)?
                .ok_or(ChainStateError::MissingHeader)?;
            if entry.is_failed() {
                return Err(ChainStateError::InvalidHeader(
                    "ancestor header marked invalid",
                ));
            }
            if entry.height != height - 1 {
                return Err(ChainStateError::CorruptIndex(
                    "invalid header promotion path",
                ));
            }
            if best.is_some_and(|(tip, _)| tip == hash)
                || (entry.has_block() && self.index.height_hash(entry.height)? == Some(hash))
            {
                break;
            }
            hash = entry.prev_hash;
            height = entry.height;
        }
        Ok(())
    }

    /// Called under the chain writer for a consensus-invalid body. Verification
    /// workers may finish out of order, including after another writer has
    /// changed the selected branch. Only rewind a descendant of this header.
    pub fn reject_indexed_block(&self, hash: &Hash256) -> Result<(), ChainStateError> {
        let Some(entry) = self.header_entry(hash)? else {
            return Ok(());
        };
        if self.height_hash(entry.height)? == Some(*hash) {
            return Err(ChainStateError::CorruptIndex(
                "refusing to reject an active block",
            ));
        }
        let mut batch = WriteBatch::new();
        self.mark_header_failed(&mut batch, hash)?;
        self.delete_unconnected_block(&mut batch, hash);
        if let Some(selected) = self.best_header()? {
            if self.header_ancestor_hash(&selected.hash, entry.height)? == Some(*hash) {
                let fallback = match self.reorg_fallback()? {
                    Some(original) => original,
                    None => {
                        self.best_block()?
                            .ok_or(ChainStateError::MissingHeader)?
                            .hash
                    }
                };
                return self.commit_reorg_header(batch, &fallback);
            }
        }
        self.commit_batch(batch)
    }

    pub fn reorg_fallback(&self) -> Result<Option<Hash256>, ChainStateError> {
        self.store
            .get(Column::Meta, REORG_FALLBACK)?
            .map(|bytes| {
                bytes
                    .try_into()
                    .map_err(|_| ChainStateError::CorruptIndex("invalid reorg fallback"))
            })
            .transpose()
    }

    /// A disconnected side block may still name a file pruned in lite
    /// mode. Only count a body that can actually be used for activation.
    pub fn retained_block_location(
        &self,
        hash: &Hash256,
    ) -> Result<Option<FileLocation>, ChainStateError> {
        if let Some(location) = self.block_location(hash)? {
            if self.blocks.location_fits(location)? {
                return Ok(Some(location));
            }
        }
        Ok(None)
    }

    /// Called under the chain writer. Only catch up heights whose normal
    /// expiry was skipped during this trial. Keep the marker until the final
    /// batch so a restart can safely repeat an interrupted cleanup.
    pub fn finish_reorg(&self) -> Result<(), ChainStateError> {
        let Some(hash) = self.reorg_fallback()? else {
            return Ok(());
        };
        let original = self
            .header_entry(&hash)?
            .ok_or(ChainStateError::MissingHeader)?;
        let tip = self.best_block()?.ok_or(ChainStateError::MissingHeader)?;
        if tip.hash != hash && tip.chainwork <= original.chainwork {
            return Err(ChainStateError::CorruptIndex("unfinished reorg trial"));
        }
        let mut batch = WriteBatch::new();
        if self.options.prune_undo {
            let old = i64::from(original.height);
            let new = i64::from(tip.height);
            let mut start = (old - Self::undo_retention(old)).max(0);
            let end = new - Self::undo_retention(new) - 1;
            while start <= end {
                let last = end.min(start + 255);
                self.prune_undo_range(start, last, &mut batch)?;
                if last < end {
                    self.commit_batch(std::mem::take(&mut batch))?;
                }
                start = last + 1;
            }
        }
        batch.delete(Column::Meta, REORG_FALLBACK);
        self.commit_batch(batch)
    }
}
