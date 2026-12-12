use super::*;

#[cfg(unix)]
mod crash;
mod selection;

impl Fixture {
    fn reopen(&mut self, file_size: u64) {
        self.cs.sync().unwrap();
        self.cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            self.store.clone(),
            FlatFileStore::new(self._dir.path(), file_size).unwrap(),
            FlatFileStore::new_with_prefix(self._dir.path(), "undo", file_size).unwrap(),
            1024,
            self.cs.options(),
        ));
        self.cs.recover_flatfiles_on_startup().unwrap();
    }

    #[cfg(feature = "operator")]
    fn submit(&self, block: &Block) -> serde_json::Value {
        let hex = crate::bytes_to_hex(&block.consensus_encode().unwrap());
        crate::rpc::rpc_submitblock(
            &self.cs,
            &self.writer,
            &self.pool,
            &self.fees,
            vec![serde_json::Value::String(hex)],
            &self.params,
            &self.flags,
            &self.policy,
            &|| false,
        )
        .unwrap()
    }

    // Regtest normally has equal proof per block. Model a harder original
    // branch in the index, with the exact work of the longer trial prefix.
    fn long_trial(&self, depth: i32, length: usize) -> (Hash256, Vec<Hash256>) {
        let mut original = self.fork;
        for i in 1..=depth {
            original = self.mine(100 + i, Vec::new());
        }
        let mut side = Vec::new();
        let mut prev = self.fork;
        for _ in 0..length {
            prev = self.side(prev, Vec::new(), true).header.hash();
            side.push(prev);
        }
        let mut entry = self.cs.header_entry(&original).unwrap().unwrap();
        entry.chainwork = self.cs.header_entry(&prev).unwrap().unwrap().chainwork;
        let index = fluxd_chainstate::index::ChainIndex::new(self.store.clone());
        let mut batch = WriteBatch::new();
        index.put_header(&mut batch, &original, &entry);
        index.set_best_header(&mut batch, &original);
        self.cs.commit_batch(batch).unwrap();
        (original, side)
    }
}

#[test]
fn reorg_long_trial_retains_undo_and_restores_across_a_restart() {
    for (length, interrupt) in [(42, false), (40, true), (310, true)] {
        let mut f = if length > 288 {
            Fixture::with_storage(ChainStateOptions::lite(), 1024)
        } else {
            Fixture::new()
        };
        let (original, side) = f.long_trial(39, length);
        let last = *side.last().unwrap();
        let bad = f.side(last, vec![spend([19; 32], 0, 500)], true);
        if interrupt {
            let result = f
                .activation()
                .run(&|| f.cs.best_block().unwrap().unwrap().hash == last)
                .unwrap();
            assert!(result.disconnected);
            assert_eq!(f.cs.best_block().unwrap().unwrap().hash, last);
            assert!(f.cs.has_block_undo(&side[0]).unwrap());
            assert!(f.cs.has_block_undo(&f.fork).unwrap());
            assert_eq!(
                f.store.get(Column::Meta, REORG_FALLBACK).unwrap().unwrap(),
                original
            );
            f.reopen(if length > 288 { 1024 } else { 16_000_000 });
        }
        let result = f.activation().run(&|| false).unwrap();
        assert_eq!(result.rejection.as_deref(), Some("missing input"));
        assert!(f
            .cs
            .header_entry(&bad.header.hash())
            .unwrap()
            .unwrap()
            .is_failed());
        assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original);
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original);
        for height in 100..=139 {
            let hash = f.cs.height_hash(height).unwrap().unwrap();
            assert!(f.cs.has_block_undo(&hash).unwrap(), "height {height}");
            f.cs.read_block(f.cs.block_location(&hash).unwrap().unwrap())
                .unwrap();
        }
        assert!(!f.cs.has_block_undo(&side[0]).unwrap());
        assert_eq!(f.store.get(Column::Meta, REORG_FALLBACK).unwrap(), None);
    }
}

#[test]
fn reorg_long_winner_releases_extra_undo_only_after_beating_original_work() {
    let f = Fixture::with_storage(ChainStateOptions::lite(), 1024);
    let (original, side) = f.long_trial(39, 310);
    let winner = f.side(*side.last().unwrap(), Vec::new(), false);
    let activation = f.activation();
    assert!(!activation.run(&|| false).unwrap().disconnected);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original);
    let bytes = winner.consensus_encode().unwrap();
    let outcome = activation
        .stage_and_run(winner.header.hash(), &bytes, &|| false)
        .unwrap();
    assert!(outcome.disconnected && outcome.rejection.is_none());
    assert_eq!(
        f.cs.best_block().unwrap().unwrap().hash,
        winner.header.hash()
    );
    assert_eq!(f.store.get(Column::Meta, REORG_FALLBACK).unwrap(), None);
    assert_eq!(
        f.store.scan_prefix(Column::BlockUndo, &[]).unwrap().len(),
        41
    );
    assert!(!f.cs.has_block_undo(&side[269]).unwrap());
    assert!(f.cs.has_block_undo(&side[270]).unwrap());
}

#[test]
fn reorg_resumed_trial_defers_conflicts_until_it_really_wins() {
    for stop_at_fork in [true, false] {
        let f = Fixture::new();
        f.mine(101, Vec::new());
        f.mine(102, Vec::new());
        let original = f.mine(103, Vec::new());
        let resident = spend(f.funding, 2, 90_000);
        f.admit(&resident);
        f.admit(&child(&resident));
        let first = f.side(f.fork, Vec::new(), true).header.hash();
        let second = f.side(first, vec![spend(f.funding, 2, 83_000)], true);
        let third = f.side(second.header.hash(), Vec::new(), true);
        f.side(third.header.hash(), vec![spend([44; 32], 0, 100)], true);
        let stop = if stop_at_fork { f.fork } else { first };
        f.activation()
            .run(&|| f.cs.best_block().unwrap().unwrap().hash == stop)
            .unwrap();
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, stop);
        assert_eq!(f.pool.lock().unwrap().size(), 2);
        let result = f.activation().run(&|| false).unwrap();
        assert_eq!(result.rejection.as_deref(), Some("missing input"));
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original);
        assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original);
        let pool = f.pool.lock().unwrap();
        assert!(pool.contains(&id(&resident)));
        assert_eq!(
            pool.get(&id(&child(&resident))).unwrap().parents,
            vec![id(&resident)]
        );
        assert!(!pool.is_reconciling());
        // Even when fee estimation was disabled by a header gap, a
        // provisional process_block would have raised best_seen_height.
        let mut fees = f.fees.lock().unwrap();
        fees.process_block(1, &[], true);
        assert_eq!(fees.revision(), 1);
        assert_eq!(f.store.get(Column::Meta, REORG_FALLBACK).unwrap(), None);
    }
}

#[test]
fn reorg_just_inside_depth_limit_can_resume_after_one_disconnect() {
    let mut f = Fixture::new();
    let (original, side) = f.long_trial(39, 42);
    let winner = f.side(*side.last().unwrap(), Vec::new(), true);
    let first_parent = f.cs.height_hash(138).unwrap().unwrap();
    f.activation()
        .run(&|| f.cs.best_block().unwrap().unwrap().hash == first_parent)
        .unwrap();
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, first_parent);
    assert_eq!(f.cs.reorg_fallback().unwrap(), Some(original));
    f.reopen(16_000_000);
    let outcome = f.activation().run(&|| false).unwrap();
    assert!(outcome.disconnected && outcome.rejection.is_none());
    assert_eq!(
        f.cs.best_block().unwrap().unwrap().hash,
        winner.header.hash()
    );
    assert_eq!(f.cs.reorg_fallback().unwrap(), None);
}

#[test]
fn reorg_original_depth_limit_still_applies_after_one_disconnect() {
    let f = Fixture::new();
    let (_, side) = f.long_trial(39, 42);
    let next = f.side(*side.last().unwrap(), Vec::new(), true);
    let target = f.side(next.header.hash(), Vec::new(), true);
    let original = f.mine(140, Vec::new());
    assert_eq!(
        f.cs.best_header().unwrap().unwrap().hash,
        target.header.hash()
    );
    assert!(!f.activation().run(&|| false).unwrap().disconnected);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original);
    // A different pending trial had already unwound one original block.
    // The new candidate still requires disconnecting 40 original blocks.
    let mut batch = f.cs.disconnect_block(&original).unwrap();
    batch.put(Column::Meta, REORG_FALLBACK, original);
    f.cs.commit_batch(batch).unwrap();
    f.activation().run(&|| false).unwrap();
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original);
    assert_eq!(f.cs.reorg_fallback().unwrap(), None);
    assert!(f.cs.has_unconnected_block(&side[0]).unwrap());
}

#[test]
fn reorg_resumed_winner_retries_interrupted_undo_cleanup_at_equal_tips() {
    let mut f = Fixture::new();
    let (original, side) = f.long_trial(2, 300);
    let winner = f
        .side(*side.last().unwrap(), Vec::new(), true)
        .header
        .hash();
    let pause = side[298];
    f.activation()
        .run(&|| f.cs.best_block().unwrap().unwrap().hash == pause)
        .unwrap();
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, pause);
    // Last equal-work block, first superior block, first cleanup batch.
    *f.store.fail_after.lock().unwrap() = Some(3);
    let err = f.activation().run(&|| false).err().unwrap();
    assert_eq!(err, "injected after commit");
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, winner);
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, winner);
    assert_eq!(f.cs.reorg_fallback().unwrap(), Some(original));
    assert!(!f.pool.lock().unwrap().is_reconciling());
    f.reopen(16_000_000);
    let mut announcements = crate::BLOCK_ANNOUNCE
        .get_or_init(|| tokio::sync::broadcast::channel(1024).0)
        .subscribe();
    assert_eq!(
        crate::collect_missing_blocks_filtered(&f.cs, 32, true, |_, _| Ok(true)).unwrap(),
        None
    );
    f.activation().run(&|| false).unwrap();
    f.activation().run(&|| false).unwrap();
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, winner);
    let mut count = 0;
    while let Ok(hash) = announcements.try_recv() {
        count += usize::from(hash == winner);
    }
    assert_eq!(count, 1);
    assert_eq!(f.cs.reorg_fallback().unwrap(), None);
    assert_eq!(
        f.store.scan_prefix(Column::BlockUndo, &[]).unwrap().len(),
        41
    );
}

#[test]
fn reorg_shutdown_at_restoration_keeps_the_unchanged_resident_graph() {
    let f = Fixture::new();
    let original = f.mine(101, Vec::new());
    for index in 0..10 {
        f.admit(&spend(f.funding, index, 90_000));
    }
    let first = f.side(f.fork, vec![spend(f.funding, 0, 80_000)], true);
    let bad = f.side(first.header.hash(), vec![spend([41; 32], 0, 100)], true);
    let before = f.pool.lock().unwrap().txids();
    let result = f
        .activation()
        .run(&|| {
            f.cs.best_block().unwrap().unwrap().hash == original
                && f.cs
                    .header_entry(&bad.header.hash())
                    .unwrap()
                    .unwrap()
                    .is_failed()
        })
        .unwrap();
    assert!(result.rejection.is_some());
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original);
    assert_eq!(f.cs.reorg_fallback().unwrap(), None);
    let pool = f.pool.lock().unwrap();
    assert_eq!(pool.txids(), before);
    assert!(!pool.is_reconciling());
}

#[test]
fn reorg_missing_original_body_defers_before_the_first_disconnect() {
    let f = Fixture::new();
    let (_, _, first) = f.old_chain();
    let original = f.cs.best_block().unwrap().unwrap();
    let mut prev = f.fork;
    for _ in 0..3 {
        prev = f.side(prev, Vec::new(), true).header.hash();
    }
    let mut batch = WriteBatch::new();
    batch.delete(Column::BlockIndex, first);
    f.cs.commit_batch(batch).unwrap();
    let result = f.activation().run(&|| false).unwrap();
    assert!(!result.disconnected);
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original.hash);
    assert!(f.cs.has_block_undo(&original.hash).unwrap());
    assert_eq!(f.cs.reorg_fallback().unwrap(), None);
}

#[test]
fn reorg_failed_descendants_cannot_reselect_the_rejected_header_path() {
    let f = Fixture::new();
    f.old_chain();
    let original = f.cs.best_block().unwrap().unwrap();
    let first = f.side(f.fork, Vec::new(), true);
    let bad = f.side(first.header.hash(), vec![spend([99; 32], 0, 300)], true);
    let third = f.side(bad.header.hash(), Vec::new(), true);
    let fourth = f.side(third.header.hash(), Vec::new(), true);
    assert!(f.activation().run(&|| false).unwrap().rejection.is_some());
    for child in [&third, &fourth] {
        let mut batch = WriteBatch::new();
        let result = f.cs.insert_headers_batch(
            std::slice::from_ref(&child.header),
            &f.params.consensus,
            &mut batch,
        );
        assert!(matches!(
            result,
            Err(ChainStateError::InvalidHeader(
                "ancestor header marked invalid"
            ))
        ));
        assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original.hash);
    }
    assert!(f.cs.reconsider_block(&bad.header.hash()).unwrap());
    assert_eq!(
        f.cs.best_header().unwrap().unwrap().hash,
        fourth.header.hash()
    );
}

#[test]
#[cfg(feature = "operator")]
fn reorg_submitblock_failure_rewinds_only_the_selected_path() {
    for selected in [true, false] {
        let f = Fixture::new();
        let invalid = f.side(f.fork, vec![spend([70; 32], 0, 800)], false);
        f.side(invalid.header.hash(), Vec::new(), false);
        let expected = if selected {
            f.fork
        } else {
            let other = f.side(f.fork, vec![spend(f.funding, 3, 75_000)], false);
            let next = f.side(other.header.hash(), Vec::new(), false);
            f.side(next.header.hash(), Vec::new(), false).header.hash()
        };
        *f.store.check_selection_lock.lock().unwrap() = Some(f.writer.clone());
        assert_eq!(f.submit(&invalid).as_str(), Some("duplicate"));
        assert!(f.store.check_selection_lock.lock().unwrap().is_none());
        assert!(f
            .cs
            .header_entry(&invalid.header.hash())
            .unwrap()
            .unwrap()
            .is_failed());
        assert_eq!(f.cs.best_header().unwrap().unwrap().hash, expected);
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, f.fork);
    }
}

#[test]
#[cfg(feature = "operator")]
fn reorg_submitblock_selects_competing_headers_under_the_writer() {
    let f = Fixture::new();
    f.mine(101, Vec::new());
    let side = f.side(f.fork, Vec::new(), false);
    let submitted = f.side(side.header.hash(), Vec::new(), false);
    let other = f.side(f.fork, vec![spend(f.funding, 2, 88_333)], false);
    let next = f.side(other.header.hash(), Vec::new(), false);
    let selected = f.side(next.header.hash(), Vec::new(), false);
    *f.store.check_selection_lock.lock().unwrap() = Some(f.writer.clone());
    assert_eq!(f.submit(&submitted).as_str(), Some("duplicate"));
    assert!(f.store.check_selection_lock.lock().unwrap().is_none());
    assert!(f
        .cs
        .has_unconnected_block(&submitted.header.hash())
        .unwrap());
    assert_eq!(
        f.cs.best_header().unwrap().unwrap().hash,
        selected.header.hash()
    );
}

#[test]
#[cfg(feature = "operator")]
fn reorg_submitblock_direct_extension_of_trial_does_not_purge_residents() {
    let f = Fixture::new();
    f.mine(101, Vec::new());
    let original = f.mine(102, Vec::new());
    let resident = spend(f.funding, 1, 90_000);
    f.admit(&resident);
    f.admit(&child(&resident));
    let first = f.side(f.fork, Vec::new(), true);
    let second = f.side(first.header.hash(), vec![spend(f.funding, 1, 85_000)], true);
    f.side(second.header.hash(), vec![spend([12; 32], 0, 400)], true);
    f.activation()
        .run(&|| f.cs.best_block().unwrap().unwrap().hash == first.header.hash())
        .unwrap();
    let mut batch = WriteBatch::new();
    f.cs.delete_unconnected_block(&mut batch, &second.header.hash());
    f.cs.commit_batch(batch).unwrap();
    assert_eq!(f.submit(&second).as_str(), Some("duplicate"));
    assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original);
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, original);
    assert_eq!(f.pool.lock().unwrap().size(), 2);
    assert_eq!(f.cs.reorg_fallback().unwrap(), None);
}

#[test]
fn reorg_announcement_obeys_the_same_two_block_header_gap_as_sync() {
    let f = Fixture::new();
    let mut recv = crate::BLOCK_ANNOUNCE
        .get_or_init(|| tokio::sync::broadcast::channel(1024).0)
        .subscribe();
    let first = f.side(f.fork, vec![spend(f.funding, 7, 83_217)], true);
    let second = f.side(first.header.hash(), Vec::new(), false);
    let third = f.side(second.header.hash(), Vec::new(), false);
    f.side(third.header.hash(), Vec::new(), false);
    f.activation().run(&|| false).unwrap();
    assert_eq!(
        f.cs.best_block().unwrap().unwrap().hash,
        first.header.hash()
    );
    f.activation()
        .stage_and_run(
            second.header.hash(),
            &second.consensus_encode().unwrap(),
            &|| false,
        )
        .unwrap();
    let mut published = Vec::new();
    while let Ok(hash) = recv.try_recv() {
        if [first.header.hash(), second.header.hash()].contains(&hash) {
            published.push(hash);
        }
    }
    assert_eq!(published, [second.header.hash()]);
}

#[test]
fn reorg_saved_tip_precedes_fast_path_even_after_stalled_header_rewind() {
    for rewind in [false, true] {
        let f = Fixture::new();
        f.old_chain();
        let original = f.cs.best_block().unwrap().unwrap();
        let b1 = f.side(f.fork, Vec::new(), true);
        let b2 = f.side(b1.header.hash(), Vec::new(), true);
        let b3 = f.side(b2.header.hash(), Vec::new(), false);
        let mut bad = b3.clone();
        bad.transactions[0].vout[0].value -= 1;
        let hash = b3.header.hash();
        let result = f
            .activation()
            .stage_and_run(hash, &bad.consensus_encode().unwrap(), &|| {
                f.cs.best_block().unwrap().unwrap().hash == b2.header.hash()
                    && !f.cs.has_unconnected_block(&hash).unwrap()
            })
            .unwrap();
        assert!(result.rejection.is_some());
        assert!(!f.cs.has_unconnected_blocks());
        assert!(!f.cs.header_entry(&hash).unwrap().unwrap().is_failed());
        if rewind {
            f.cs.set_best_header(&b2.header.hash()).unwrap();
        }
        assert_eq!(
            crate::collect_missing_blocks_filtered(&f.cs, 32, true, |_, _| Ok(true)).unwrap(),
            None
        );
        f.activation().run(&|| false).unwrap();
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, original.hash);
        assert_eq!(
            f.cs.best_header().unwrap().unwrap().hash,
            if rewind { original.hash } else { hash }
        );
        assert_eq!(f.store.get(Column::Meta, REORG_FALLBACK).unwrap(), None);
    }
}
