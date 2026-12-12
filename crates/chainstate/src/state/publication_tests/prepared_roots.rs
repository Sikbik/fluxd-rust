use super::*;
use crate::assumeutxo::build_shielded_regtest_chain;
use crate::shielded::{ROOT_HASHES, TREE_DECODES};

// Reuse the regtest chain with synthetic proofs. Block 1 changes both trees,
// block 2 spends against its Sapling anchor and changes only Sapling.
struct Candidate<'a> {
    block: &'a Block,
    height: i32,
    flags: &'a ValidationFlags,
    bytes: Vec<u8>,
    txids: Vec<Hash256>,
}

impl<'a> Candidate<'a> {
    fn new(
        block: &'a Block,
        height: i32,
        flags: &'a ValidationFlags,
        params: &ChainParams,
    ) -> Self {
        Self {
            block,
            height,
            flags,
            bytes: block.consensus_encode().unwrap(),
            txids: validate_block_with_txids(block, height, &params.consensus, flags).unwrap(),
        }
    }

    fn batch<S: KeyValueStore>(&self, state: &ChainState<S>, params: &ChainParams) -> WriteBatch {
        state
            .connect_block_with_preverified(
                self.block,
                self.height,
                params,
                self.flags,
                true,
                Some(&self.txids),
                Some(&PreverifiedFluxnodeSigs::default()),
                None,
                Some(&ConnectMetrics::default()),
                Some(&self.bytes),
                None,
            )
            .unwrap()
    }

    fn prepare<'b, S: KeyValueStore>(
        &self,
        pending: &'b mut PendingBlocks<'_, S>,
    ) -> Result<PreparedBlock<'b, S>, ChainStateError> {
        pending.prepare_preverified(
            self.block,
            self.height,
            self.flags,
            &self.txids,
            &PreverifiedFluxnodeSigs::default(),
            None,
            &ConnectMetrics::default(),
            &self.bytes,
        )
    }
}

fn headers(state: &ChainState<TestStore>, params: &ChainParams, blocks: &[Block]) {
    let mut batch = WriteBatch::new();
    let headers: Vec<_> = blocks.iter().map(|b| b.header.clone()).collect();
    state
        .insert_headers_batch_with_pow(&headers, &params.consensus, &mut batch, false)
        .unwrap();
    state.commit_batch(batch).unwrap();
}

fn at_genesis(
    params: &ChainParams,
    blocks: &[Block],
    flags: &ValidationFlags,
) -> (tempfile::TempDir, ChainState<TestStore>) {
    let pair = test_state(TestStore::default());
    headers(&pair.1, params, blocks);
    let genesis = Candidate::new(&blocks[0], 0, flags, params);
    pair.1.commit_batch(genesis.batch(&pair.1, params)).unwrap();
    pair
}

#[test]
fn prepared_and_mutable_connections_publish_identical_shielded_state() {
    let (_, params, blocks, flags, _dir) = build_shielded_regtest_chain();
    let (_a, normal) = at_genesis(&params, &blocks, &flags);
    let (_b, prepared) = at_genesis(&params, &blocks, &flags);
    let mut pending = prepared.pending_blocks(&params);
    for (height, block) in blocks.iter().enumerate().skip(1) {
        let candidate = Candidate::new(block, height as i32, &flags, &params);
        ROOT_HASHES.set((0, 0));
        let batch = candidate.batch(&normal, &params);
        // One intermediate JoinSplit hash and one final Sprout hash at height 1.
        let connect_hashes = if height == 1 { (2, 1) } else { (0, 1) };
        assert_eq!(ROOT_HASHES.replace((0, 0)), connect_hashes);
        TREE_DECODES.set((0, 0));
        normal.commit_batch(batch).unwrap();
        assert_eq!(TREE_DECODES.get(), (usize::from(height == 1), 1));
        assert_eq!(ROOT_HASHES.replace((0, 0)), (usize::from(height == 1), 1));

        let ready = candidate.prepare(&mut pending).unwrap();
        assert_eq!(ROOT_HASHES.replace((0, 0)), connect_hashes);
        TREE_DECODES.set((0, 0));
        ready.commit().unwrap();
        assert_eq!(TREE_DECODES.get(), (0, 0), "prepared commit decoded a tree");
        assert_eq!(ROOT_HASHES.get(), (0, 0), "prepared commit rehashed a tree");

        for column in Column::ALL {
            assert_eq!(
                normal.store().scan_prefix(column, &[]).unwrap(),
                prepared.store().scan_prefix(column, &[]).unwrap(),
                "{column:?} at {height}"
            );
        }
        assert_eq!(
            normal.shielded_cache_snapshot().unwrap(),
            prepared.shielded_cache_snapshot().unwrap()
        );
        assert_eq!(
            prepared.sapling_root().unwrap(),
            block.header.final_sapling_root
        );
        let stored = ShieldedTreesCache::load(prepared.store()).unwrap();
        assert_eq!(
            sprout_tree_to_bytes(&prepared.shielded_cache_sprout_tree().unwrap()).unwrap(),
            stored.sprout_bytes
        );
        assert_eq!(
            sapling_tree_to_bytes(&prepared.shielded_cache_sapling_tree().unwrap()).unwrap(),
            stored.sapling_bytes
        );
        assert_eq!(stored.sprout_root, prepared.current_sprout_root().unwrap());
        assert_eq!(stored.sapling_root, prepared.sapling_root().unwrap());
        assert_eq!(
            prepared.anchors_sprout.get(&stored.sprout_root).unwrap(),
            Some(stored.sprout_bytes)
        );
        assert_eq!(
            prepared.anchors_sapling.get(&stored.sapling_root).unwrap(),
            Some(Vec::new())
        );
    }
}

#[test]
fn shielded_proposal_does_not_publish_either_tree() {
    let (_, params, blocks, flags, _dir) = build_shielded_regtest_chain();
    let (_data, state) = at_genesis(&params, &blocks, &flags);
    let before = state.shielded_cache_snapshot().unwrap();
    let stored = state.store().scan_prefix(Column::Meta, &[]).unwrap();
    let candidate = Candidate::new(&blocks[1], 1, &flags, &params);
    state
        .validate_block_proposal(candidate.block, 1, &params, &flags, Some(&candidate.bytes))
        .unwrap();
    assert_eq!(state.shielded_cache_snapshot().unwrap(), before);
    assert_eq!(
        state.store().scan_prefix(Column::Meta, &[]).unwrap(),
        stored
    );
    assert_eq!(
        sprout_tree_to_bytes(&state.shielded_cache_sprout_tree().unwrap()).unwrap(),
        before.1
    );
    assert_eq!(
        sapling_tree_to_bytes(&state.shielded_cache_sapling_tree().unwrap()).unwrap(),
        before.3
    );
}

#[test]
fn dropped_preparations_and_sibling_trees_stay_separate() {
    let (_, params, blocks, flags, _dir) = build_shielded_regtest_chain();
    let (_dir, state) = at_genesis(&params, &blocks, &flags);
    let mut pending = state.pending_blocks(&params);
    let genesis = state.shielded_cache_snapshot().unwrap();
    let first = Candidate::new(&blocks[1], 1, &flags, &params);
    let mut sibling = blocks[1].clone();
    sibling.transactions[1].shielded_outputs[0].cm = [3; 32];
    sibling.transactions[1].join_splits[0].commitments[0] = [4; 32];
    let ids = [
        sibling.transactions[0].txid().unwrap(),
        sibling.transactions[1].txid().unwrap(),
    ]
    .concat();
    sibling.header.merkle_root = fluxd_primitives::hash::sha256d(&ids);
    // The first branch's otherwise valid header root cannot authenticate its sibling.
    headers(&state, &params, std::slice::from_ref(&sibling));
    assert!(matches!(
        Candidate::new(&sibling, 1, &flags, &params).prepare(&mut pending),
        Err(ChainStateError::Validation(ValidationError::InvalidBlock(
            "sapling root mismatch"
        )))
    ));
    sibling.header.final_sapling_root = state.sapling_root_after_commitments(&[[3; 32]]).unwrap();
    headers(&state, &params, std::slice::from_ref(&sibling));
    let generation = state.generation();
    drop(first.prepare(&mut pending).unwrap());
    assert_eq!(state.generation(), generation);
    assert_eq!(state.shielded_cache_snapshot().unwrap(), genesis);
    assert!(!state
        .sapling_anchor_exists(&blocks[1].header.final_sapling_root)
        .unwrap());

    let other = Candidate::new(&sibling, 1, &flags, &params);
    let ready = other.prepare(&mut pending).unwrap();
    state.commit_batch(WriteBatch::new()).unwrap();
    ready.commit().unwrap();
    let fork = state.shielded_cache_snapshot().unwrap();
    assert_eq!(fork.2, sibling.header.final_sapling_root);
    assert_eq!(
        fork.0,
        ShieldedTreesCache::load(state.store()).unwrap().sprout_root
    );
    state
        .commit_batch(state.disconnect_block(&sibling.header.hash()).unwrap())
        .unwrap();
    assert_eq!(state.shielded_cache_snapshot().unwrap(), genesis);
    assert!(!state.sprout_anchor_exists(&fork.0).unwrap());
    assert!(!state.sapling_anchor_exists(&fork.2).unwrap());

    first.prepare(&mut pending).unwrap().commit().unwrap();
    let original = state.shielded_cache_snapshot().unwrap();
    assert_ne!(original.0, fork.0);
    assert_ne!(original.2, fork.2);
    assert_eq!(original.2, blocks[1].header.final_sapling_root);
    let mut remove = WriteBatch::new();
    state.anchors_sapling.remove(&mut remove, &original.2);
    state.commit_batch(remove).unwrap();
    assert!(matches!(
        Candidate::new(&blocks[2], 2, &flags, &params).prepare(&mut pending),
        Err(ChainStateError::Validation(
            ValidationError::InvalidTransaction("sapling anchor not found")
        ))
    ));

    // The public connect result is mutable. Overwrite both trees with the
    // sibling's same-size bytes while retaining the original anchor puts.
    state
        .commit_batch(state.disconnect_block(&blocks[1].header.hash()).unwrap())
        .unwrap();
    let mut mutable = first.batch(&state, &params);
    mutable.put(Column::Meta, SPROUT_TREE_KEY, fork.1.as_slice());
    mutable.put(Column::Meta, SAPLING_TREE_KEY, fork.3.as_slice());
    ROOT_HASHES.set((0, 0));
    state.commit_batch(mutable).unwrap();
    assert_eq!(ROOT_HASHES.get(), (1, 1));
    assert_eq!(state.shielded_cache_snapshot().unwrap(), fork);
}

#[test]
fn failed_prepared_publication_reloads_only_accepted_trees() {
    let (_, params, blocks, flags, _dir) = build_shielded_regtest_chain();
    let (_dir, state) = at_genesis(&params, &blocks, &flags);
    let mut pending = state.pending_blocks(&params);
    let first = Candidate::new(&blocks[1], 1, &flags, &params);
    let before = state.shielded_cache_snapshot().unwrap();
    for (fault, accepted) in [(Fault::BeforeWrite, false), (Fault::AfterWrite, true)] {
        let ready = first.prepare(&mut pending).unwrap();
        let generation = state.generation();
        *state.store().fault.lock().unwrap() = Some(fault);
        let result = if accepted {
            state.store().during(
                Pause::Written,
                || ready.commit(),
                || {
                    assert_eq!(state.generation(), generation + 1);
                    let cache = state.shielded_cache.lock().unwrap();
                    let cache = cache.as_ref().unwrap();
                    assert_eq!(cache.sprout_root, before.0);
                    assert_eq!(cache.sapling_root, before.2);
                },
            )
        } else {
            ready.commit()
        };
        assert!(matches!(result, Err(ChainStateError::Store(_))));
        assert_eq!(state.generation(), generation + 2);
        assert!(state.shielded_cache.lock().unwrap().is_none());
        let after = state.shielded_cache_snapshot().unwrap();
        assert_eq!(after != before, accepted);
        assert_eq!(after.2 == blocks[1].header.final_sapling_root, accepted);
        assert_eq!(
            state.sprout_commitment_count().unwrap(),
            if accepted { 2 } else { 0 }
        );
        assert_eq!(
            state
                .sapling_anchor_exists(&blocks[1].header.final_sapling_root)
                .unwrap(),
            accepted
        );
    }
}

// Compare the same preverified inputs in alternating order. No header window,
// durable flush, setup or disconnect time is included in the samples.
#[test]
#[ignore = "isolated timing check, run with --release --ignored --nocapture"]
fn time_prepared_roots() {
    let (state, params, blocks, flags, _dir) = build_shielded_regtest_chain();
    state.set_flatfile_sync_on_append(false);
    let mut pending = state.pending_blocks(&params);
    for height in [2, 1] {
        let block = &blocks[height];
        let candidate = Candidate::new(block, height as i32, &flags, &params);
        let rewind = || {
            state
                .commit_batch(state.disconnect_block(&block.header.hash()).unwrap())
                .unwrap()
        };
        let mut samples = [[const { Vec::new() }; 2], [const { Vec::new() }; 2]];
        for i in 0..55 {
            for path in [i % 2, 1 - i % 2] {
                rewind();
                let start = Instant::now();
                let commit;
                if path == 0 {
                    let batch = candidate.batch(&state, &params);
                    commit = Instant::now();
                    state.commit_batch(batch).unwrap();
                } else {
                    let ready = candidate.prepare(&mut pending).unwrap();
                    commit = Instant::now();
                    ready.commit().unwrap();
                }
                let end = Instant::now();
                assert_eq!(
                    state.sapling_root().unwrap(),
                    block.header.final_sapling_root
                );
                if i >= 5 {
                    samples[path][0].push(end - start);
                    samples[path][1].push(end - commit);
                }
            }
        }
        for (path, timings) in ["mutable", "prepared"].into_iter().zip(samples) {
            for (stage, mut times) in ["connect+commit", "commit"].into_iter().zip(timings) {
                times.sort_unstable();
                eprintln!(
                    "h{height} {path} {stage}, n=50 p25 {:?} median {:?} p75 {:?}",
                    times[12], times[25], times[37]
                );
            }
        }
        rewind();
    }
}
