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
        let generation = f.cs.header_rewind_generation();
        let error = f.deliver(&block).unwrap_err();
        assert_eq!(f.cs.header_rewind_generation(), generation + 1);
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

#[test]
fn stale_header_rejection_cannot_cancel_a_new_download() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let f = Fixture::new();
    let wakes = Arc::new(AtomicUsize::new(0));
    f.cs.on_header_rewind({
        let wakes = wakes.clone();
        move || {
            wakes.fetch_add(1, Ordering::SeqCst);
        }
    });
    let generation = f.cs.header_rewind_generation();
    let first = f.side(f.fork, Vec::new(), false);
    f.cs.reject_indexed_block(&first.header.hash()).unwrap();
    let current = f.cs.header_rewind_generation();
    assert_eq!(current, generation + 1);
    assert!(!f.cs.reject_header_download(generation));
    assert_eq!(f.cs.header_rewind_generation(), current);
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert!(f.cs.reject_header_download(current));
    assert_eq!(wakes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn full_header_window_wakes_on_rejection_and_discards_queued_downloads() {
    use crate::{
        DownloadedHeaders, HeaderBatch, HeaderDownloadState, MAX_UNVALIDATED_PON_HEADER_LEAD,
    };
    use std::time::Duration;
    use tokio::sync::{mpsc, Notify};

    let f = Fixture::new();
    let lead = MAX_UNVALIDATED_PON_HEADER_LEAD;
    let first = f.side(f.fork, Vec::new(), false);
    let mut tip = first.header.hash();
    for _ in 1..lead {
        tip = f.side(tip, Vec::new(), false).header.hash();
    }
    let progress = Arc::new(Notify::new());
    f.cs.on_header_rewind({
        let progress = progress.clone();
        move || progress.notify_waiters()
    });
    let mut download = HeaderDownloadState::new(&f.cs, &f.params).unwrap();
    download
        .pending
        .insert(tip, f.cs.header_entry(&tip).unwrap().unwrap());
    let mut next = first.header.clone();
    next.prev_block = tip;
    let (tx, rx) = mpsc::channel(1);
    tx.send(DownloadedHeaders {
        generation: download.rewind_generation,
        headers: HeaderBatch::Full(vec![next]),
    })
    .await
    .unwrap();
    drop(tx);
    assert!(!download.has_room(&f.cs, lead).unwrap());
    // Poll the waiter before rejecting the selected branch. A full window
    // cannot be cleared here by another block advancing the applied height.
    let wait = crate::sync_pacing::wait_for_room(Some(&progress), Duration::from_secs(60), || {
        download.has_room(&f.cs, lead)
    });
    let reject = async {
        tokio::task::yield_now().await;
        let _writer = f.writer.lock().unwrap();
        f.cs.reject_indexed_block(&first.header.hash()).unwrap();
    };
    let (result, ()) =
        tokio::join!(biased; tokio::time::timeout(Duration::from_secs(3), wait), reject);
    result.expect("rewind should wake a full window").unwrap();
    assert!(download.reset_if_rewound(&f.cs, &f.params).unwrap());
    assert_eq!(download.tip_hash, f.fork);
    assert!(download.pending.is_empty());
    assert!(download.has_room(&f.cs, lead).unwrap());
    assert!(!download.reset_if_rewound(&f.cs, &f.params).unwrap());
    // The pre-rewind reply must never reach validation or reset a fresh peer.
    crate::header_commit_loop(
        rx,
        f.cs.clone(),
        f.params.clone(),
        f.writer.clone(),
        lead,
        1,
        Arc::new(Mutex::new(
            crate::init_header_cursor(&f.cs, &f.params).unwrap(),
        )),
        Arc::new(crate::HeaderMetrics::default()),
        Arc::new(Notify::new()),
    )
    .await
    .unwrap();
    assert_eq!(download.rewind_generation, f.cs.header_rewind_generation());
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, f.fork);
    let honest = f.side(f.fork, vec![spend([22; 32], 1, 14)], false);
    assert_eq!(
        f.cs.best_header().unwrap().unwrap().hash,
        honest.header.hash()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseded_header_commit_keeps_new_lookahead_and_drops_old_orphans() {
    use crate::{CompactBlockHeader, DownloadedHeaders, HeaderBatch};
    use fluxd_consensus::params::Checkpoint;
    use std::time::Duration;
    use tokio::sync::{mpsc, Notify};

    let mut f = Fixture::new();
    // Build the checkpoint sequence independently, using the normal retargets.
    let reference = Fixture::new();
    assert_eq!(reference.fork, f.fork);
    let first = reference.side(reference.fork, Vec::new(), false).header;
    let second = reference.side(first.hash(), Vec::new(), false).header;
    let orphan = reference.side(second.hash(), Vec::new(), false).header;
    let params = Arc::make_mut(&mut f.params);
    for (height, header) in [(101, &first), (102, &second), (103, &orphan)] {
        params.consensus.checkpoints.push(Checkpoint {
            height,
            hash: header.hash(),
        });
    }
    let generation = f.cs.header_rewind_generation();
    // The noncontiguous first two replies force the orphan into pending.
    // The last one is the next generation's lookahead during the failing write.
    let (tx, rx) = mpsc::channel(3);
    for (generation, header) in [
        (generation, &orphan),
        (generation, &first),
        (generation + 1, &second),
    ] {
        tx.try_send(DownloadedHeaders {
            generation,
            headers: HeaderBatch::Compact(vec![CompactBlockHeader::from_header(header.clone())]),
        })
        .unwrap();
    }
    drop(tx);
    let (started_tx, started) = oneshot::channel();
    let (resume, resume_rx) = oneshot::channel();
    *f.store.pause.lock().unwrap() = Some((started_tx, resume_rx));
    *f.store.fail_after.lock().unwrap() = Some(1);
    let commits = tokio::spawn(crate::header_commit_loop(
        rx,
        f.cs.clone(),
        f.params.clone(),
        f.writer.clone(),
        32,
        1,
        Arc::new(Mutex::new(
            crate::init_header_cursor(&f.cs, &f.params).unwrap(),
        )),
        Arc::new(crate::HeaderMetrics::default()),
        Arc::new(Notify::new()),
    ));
    // Advance the generation after the first write is visible but before
    // the original writer reports its late error.
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    assert!(f.cs.reject_header_download(generation));
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), commits)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(f.cs.header_rewind_generation(), generation + 1);
    assert_eq!(f.cs.best_header().unwrap().unwrap().hash, second.hash());
    assert!(f.cs.header_entry(&orphan.hash()).unwrap().is_none());
    assert!(f.store.fail_after.lock().unwrap().is_none());
}
