use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

#[test]
fn fjall_readers_see_complete_tips_across_reconnects_and_overlay_flushes() {
    let dir = tempfile::tempdir().unwrap();
    let chain = reopen(dir.path());
    let params = chain_params(Network::Regtest);
    let lock = Mutex::new(());
    let flags = ValidationFlags::default();
    ensure_genesis(&chain, &params, &flags, None, &lock).unwrap();
    append(&chain, &params, 1);
    let parent = chain.utxo_set_info().unwrap();
    let coinbase = build_coinbase_tx(2, &params, vec![0x51]);
    let point = OutPoint {
        hash: coinbase.txid().unwrap(),
        index: 0,
    };
    let tip = connect_regtest_block(&chain, &params, 2, vec![coinbase]);
    let child = chain.utxo_set_info().unwrap();
    let coin = chain.utxo_entry(&point).unwrap().unwrap();
    let location = chain.block_location(&tip).unwrap().unwrap();
    let bytes = chain.read_block(location).unwrap();
    let block = Block::consensus_decode(&bytes).unwrap();
    assert_ne!(parent.utxo_commitment_v1, child.utxo_commitment_v1);

    // Use the same bounded test for longer release drills. A one-slot channel
    // per reader keeps them active across flushes without relying on sleeps.
    let rounds = std::env::var("FLUXD_TEST_PUBLICATION_ROUNDS")
        .map(|n| n.parse::<usize>().unwrap().clamp(32, 4096))
        .unwrap_or(32);
    let epoch = AtomicUsize::new(0);
    let mut guard = IbdBatchGuard::enter(&chain, &lock, true, 0).unwrap();
    std::thread::scope(|scope| {
        let read = || {
            let before = epoch.load(Ordering::SeqCst);
            let info = chain.utxo_set_info().unwrap();
            assert!(info == parent || info == child, "mixed snapshot {info:?}");
            let cached = chain.utxo_entry(&point).unwrap();
            let stored = chain.utxo_exists(&point).unwrap();
            // Independent point reads can span publications. Compare them
            // only when the entire read stayed inside a stable writer epoch.
            if before.is_multiple_of(2) && epoch.load(Ordering::SeqCst) == before {
                let connected = before.is_multiple_of(4);
                assert_eq!(&info, if connected { &child } else { &parent });
                assert_eq!(cached.as_ref(), connected.then_some(&coin));
                assert_eq!(stored, connected);
            }
        };
        let readers = (0..3)
            .map(|_| {
                let (send, recv) = mpsc::sync_channel(1);
                scope.spawn(move || {
                    for () in recv {
                        read();
                        read();
                    }
                });
                send
            })
            .collect::<Vec<_>>();
        for step in 0..2 * rounds {
            for reader in &readers {
                reader.send(()).unwrap();
            }
            let batch = if step.is_multiple_of(2) {
                chain.disconnect_block(&tip).unwrap()
            } else {
                chain
                    .connect_block(
                        &block,
                        2,
                        &params,
                        &flags,
                        true,
                        None,
                        None,
                        Some(&bytes),
                        Some(location),
                    )
                    .unwrap()
            };
            epoch.fetch_add(1, Ordering::SeqCst);
            chain.commit_batch(batch).unwrap();
            epoch.fetch_add(1, Ordering::SeqCst);
            // An odd interval alternates which branch is on disk underneath
            // the overlay, including tombstones over a persisted coin.
            if step % 7 == 0 {
                guard.flush(false).unwrap();
            }
            read();
        }
    });
    guard.flush_and_disable().unwrap();
    drop(guard);
    assert!(chain.store().ibd_overlay_metrics().flush_count >= 2);
    drop(chain);
    let reopened = reopen(dir.path());
    assert_eq!(reopened.utxo_set_info().unwrap(), child);
    assert_eq!(reopened.utxo_entry(&point).unwrap(), Some(coin));
}
