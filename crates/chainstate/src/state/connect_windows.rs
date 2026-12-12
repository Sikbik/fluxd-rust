//! Keep only the header inputs for one sequential block download. The pending
//! header download has its own, speculative history. Never import it here.

use super::*;

/// One run of block connections, bound to the same chain and parameters.
pub struct PendingBlocks<'a, S> {
    state: &'a ChainState<S>,
    params: &'a ChainParams,
    windows: HeaderValidationCache,
    published: Option<u64>,
}

/// The window can advance only by committing this exact, unmodified batch.
pub struct PreparedBlock<'a, S> {
    state: &'a ChainState<S>,
    publication: Publication,
    generation: Option<u64>,
    published: &'a mut Option<u64>,
}

impl<S: KeyValueStore> ChainState<S> {
    pub fn pending_blocks<'a>(&'a self, params: &'a ChainParams) -> PendingBlocks<'a, S> {
        PendingBlocks {
            state: self,
            params,
            windows: HeaderValidationCache::default(),
            published: None,
        }
    }
}

impl<S: KeyValueStore> PendingBlocks<'_, S> {
    /// Use the same prevalidated inputs as `connect_block_with_preverified`.
    /// Failed validation and abandoned preparations leave no published
    /// generation, so the next block must read its history from chainstate.
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_preverified(
        &mut self,
        block: &Block,
        height: i32,
        flags: &ValidationFlags,
        txids: &[Hash256],
        fluxnode_sigs: &PreverifiedFluxnodeSigs,
        checked_solution: Option<&pow_validation::CheckedSolution>,
        metrics: &ConnectMetrics,
        bytes: &[u8],
    ) -> Result<PreparedBlock<'_, S>, ChainStateError> {
        let generation = checked_solution
            .map(|_| self.state.generation())
            .filter(|g| g & 1 == 0);
        if self.published.take() != generation {
            self.windows = HeaderValidationCache::default();
        }
        let publication = self.state.connect_block_inner(
            block,
            height,
            self.params,
            flags,
            true,
            Some(txids),
            Some(fluxnode_sigs),
            checked_solution,
            Some(metrics),
            Some(bytes),
            None,
            ConnectMode::Prepared,
            generation.map(|g| (g, &mut self.windows)),
        )?;
        Ok(PreparedBlock {
            state: self.state,
            publication,
            generation,
            published: &mut self.published,
        })
    }
}

impl<S: KeyValueStore> PreparedBlock<'_, S> {
    /// Called after the usual tip and recovery checks under the writer lock.
    pub fn commit(self) -> Result<(), ChainStateError> {
        self.state.commit_publication(self.publication)?;
        // Only our publication (one odd and one even generation) may
        // separate validation and reuse, even if a reorg restores the tip.
        *self.published = self
            .generation
            .and_then(|g| g.checked_add(2))
            .filter(|g| *g == self.state.generation());
        Ok(())
    }
}
