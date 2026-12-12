//! Header selection and relay when a normal sync or submission races recovery.
use super::*;

impl Fixture {
    fn deliver(&self, block: &Block) -> Result<(), String> {
        let hash = block.header.hash();
        let mut pending = [hash].into();
        let mut received = [(
            hash,
            crate::ReceivedBlock {
                bytes: block.consensus_encode().unwrap(),
                prev_block: block.header.prev_block,
            },
        )]
        .into();
        let settings = crate::VerifySettings {
            verify_workers: 1,
            verify_queue: 4,
            shielded_workers: 1,
            ibd_batch_bytes: 0,
        };
        let (_stop, shutdown) = watch::channel(false);
        crate::connect_pending(
            &self.cs,
            &self.pool,
            &self.fees,
            &self.params,
            &self.flags,
            &crate::SyncMetrics::default(),
            &settings,
            &crate::VerifyPool::new(settings),
            &crate::ConnectMetrics::default(),
            &self.writer,
            &crate::reorg::Settings {
                policy: Arc::new(MempoolPolicy::standard(1_000, false)),
                shutdown,
            },
            &mut pending,
            &mut received,
        )
    }
}

#[test]
fn sync_rejection_persists_the_failure_and_header_rewind_together() {
    for (early, late_error) in [(true, false), (false, false), (true, true)] {
        let mut f = Fixture::new();
        // Either a worker rejects a second coinbase before the predecessor
        // arrives, or the connecting thread cannot resolve a spent outpoint.
        let block = if early {
            let first = f.side(f.fork, Vec::new(), false);
            f.side(
                first.header.hash(),
                vec![coinbase(&f.params, 102, 4)],
                false,
            )
        } else {
            f.side(f.fork, vec![spend([77; 32], 0, 400)], false)
        };
        let hash = block.header.hash();
        let child = f.side(hash, Vec::new(), false);
        assert_eq!(
            f.cs.best_header().unwrap().unwrap().hash,
            child.header.hash()
        );
        if late_error {
            *f.store.fail_after.lock().unwrap() = Some(1);
        }
        let error = f.deliver(&block).unwrap_err();
        if late_error {
            assert!(error.contains("injected after commit"), "{error}");
        } else {
            assert!(error.contains("peer invalid block"), "{error}");
        }
        f.reopen(16_000_000);
        assert!(f.cs.header_entry(&hash).unwrap().unwrap().is_failed());
        assert_eq!(f.cs.best_header().unwrap().unwrap().hash, f.fork);
        assert_eq!(f.cs.best_block().unwrap().unwrap().hash, f.fork);
        let mut batch = WriteBatch::new();
        assert!(matches!(
            f.cs.insert_headers_batch(
                std::slice::from_ref(&child.header),
                &f.params.consensus,
                &mut batch
            ),
            Err(ChainStateError::InvalidHeader(_))
        ));
        assert_eq!(f.cs.best_header().unwrap().unwrap().hash, f.fork);
    }
}

#[cfg(feature = "operator")]
#[test]
fn submitted_extensions_announce_only_within_two_headers() {
    let f = Fixture::new();
    let mut recv = crate::BLOCK_ANNOUNCE
        .get_or_init(|| tokio::sync::broadcast::channel(1024).0)
        .subscribe();
    let first = f.side(f.fork, vec![spend(f.funding, 6, 83_218)], false);
    let second = f.side(first.header.hash(), Vec::new(), false);
    let third = f.side(second.header.hash(), Vec::new(), false);
    f.side(third.header.hash(), Vec::new(), false);
    for block in [&first, &second] {
        f.submit(block);
        assert_eq!(
            f.cs.best_block().unwrap().unwrap().hash,
            block.header.hash()
        );
    }
    let mut published = Vec::new();
    while let Ok(hash) = recv.try_recv() {
        if [first.header.hash(), second.header.hash()].contains(&hash) {
            published.push(hash);
        }
    }
    assert_eq!(published, [second.header.hash()]);
}

#[test]
fn paused_trial_header_limits_use_the_original_height_in_both_directions() {
    let f = Fixture::new();
    let (original, side) = f.long_trial(39, 42);
    let last = *side.last().unwrap();
    f.side(last, Vec::new(), true);
    f.activation()
        .run(&|| f.cs.best_block().unwrap().unwrap().hash == last)
        .unwrap();
    assert_eq!(f.cs.reorg_fallback().unwrap(), Some(original));
    // Forking at height 100 is legal for the original height 139, even
    // though the temporary branch has reached height 142.
    let other = f.side(f.fork, vec![spend(f.funding, 8, 82_031)], false);
    assert_eq!(
        f.cs.header_entry(&other.header.hash())
            .unwrap()
            .unwrap()
            .height,
        101
    );

    let f = Fixture::new();
    let (_, side) = f.long_trial(39, 42);
    let original = f.mine(140, Vec::new());
    let mut batch = f.cs.disconnect_block(&original).unwrap();
    batch.put(Column::Meta, REORG_FALLBACK, original);
    f.cs.commit_batch(batch).unwrap();
    assert_eq!(f.cs.best_block().unwrap().unwrap().height, 139);
    // A height-140 original tip would require 40 disconnects here.
    let staged = f.cs.unconnected_block_bytes(&side[0]).unwrap().unwrap();
    let mut header = Block::consensus_decode(&staged).unwrap().header;
    header.nonce = [47; 32];
    let result = f.cs.insert_headers_batch_with_pow(
        &[header],
        &f.params.consensus,
        &mut WriteBatch::new(),
        false,
    );
    assert!(matches!(
        result,
        Err(ChainStateError::InvalidHeader(
            "forked chain older than max reorganization depth"
        ))
    ));
}
