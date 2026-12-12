//! Regtest reorganization with the same Fjall and flatfile durability barriers as node startup.

use super::*;
use crate::wallet::crash_harness;
use crate::{configure_durability, FjallStore, Store};
use std::cell::OnceCell;
use std::fs;
use std::path::Path;

fn open(dir: &Path) -> (Arc<ChainState<Store>>, watch::Receiver<bool>) {
    let fjall = FjallStore::open(dir.join("db")).unwrap();
    assert!(fjall.batch_is_durable());
    let db = Arc::new(Store::fjall(fjall));
    let files = |prefix, size| {
        FlatFileStore::new_with_prefix(dir.join("blocks"), prefix, size)
            .unwrap()
            .with_durability(db.durability().clone())
    };
    let cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
        db.clone(),
        files("data", 4096),
        // Each undo rolls to a fresh file so the next append can fail independently.
        files("undo", 1),
        128,
        ChainStateOptions::standard(),
    ));
    let (shutdown, rx) = watch::channel(false);
    configure_durability(&cs, shutdown);
    assert!(cs.flatfile_sync_on_append());
    (cs, rx)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Branches {
    original: Vec<Vec<u8>>,
    candidates: [Vec<u8>; 3],
}

fn interrupt(dir: &Path, case: &str) {
    let (cs, shutdown) = open(dir);
    let params = chain_params(Network::Regtest);
    let flags = ValidationFlags {
        check_script: true,
        ..Default::default()
    };
    let writer = Mutex::new(());
    ensure_genesis(&cs, &params, &flags, None, &writer).unwrap();
    // Rebuild the original branch using normal commits. Only block bytes cross
    // the process boundary, never a copy of the reference fixture's database.
    let Branches {
        original,
        candidates,
    } = serde_json::from_slice(&fs::read("blocks.json").unwrap()).unwrap();
    for (index, bytes) in original.iter().enumerate() {
        let block = Block::consensus_decode(bytes).unwrap();
        let hash = connect_regtest_block(&cs, &params, index as i32 + 1, block.transactions);
        assert_eq!(hash, block.header.hash());
    }
    let saved = cs.best_block().unwrap().unwrap().hash;
    let headers: Vec<_> = candidates
        .iter()
        .map(|bytes| Block::consensus_decode(bytes).unwrap().header)
        .collect();
    let mut batch = WriteBatch::new();
    cs.insert_headers_batch_with_pow(&headers, &params.consensus, &mut batch, false)
        .unwrap();
    for (header, bytes) in headers.iter().zip(&candidates) {
        cs.store_unconnected_block_bytes(&mut batch, &header.hash(), bytes);
    }
    cs.commit_batch(batch).unwrap();

    let stop = match case {
        "disconnect" => cs.height_hash(101).unwrap().unwrap(),
        "trial" | "undo-error" => headers[0].hash(),
        _ => panic!("unknown reorg case"),
    };
    let obstruction = OnceCell::new();
    let activation = Activation {
        chainstate: &cs,
        write_lock: &writer,
        mempool: &Mutex::new(Mempool::new(1_000_000)),
        fee_estimator: &Mutex::new(FeeEstimator::new(1_000)),
        params: &params,
        flags: &flags,
        policy: &MempoolPolicy::standard(1_000, false),
    };
    // The cancellation callback runs between commits. Never request a clean
    // cancellation or give shutdown a chance to flush the state being tested.
    let result = activation.run(&|| {
        if obstruction.get().is_some() || cs.best_block().unwrap().unwrap().hash != stop {
            return false;
        }
        assert_eq!(cs.reorg_fallback().unwrap(), Some(saved));
        if case != "undo-error" {
            crash_harness::pause();
        }
        // Force a real open failure after the next block append, before its
        // undo and corresponding Fjall batch can be published.
        let last = cs.block_index_entry(&stop).unwrap().unwrap().undo.unwrap();
        let path = dir
            .join("blocks")
            .join(format!("undo{:05}.dat", last.file_id + 1));
        fs::create_dir(&path).unwrap();
        obstruction.set(path).unwrap();
        false
    });
    assert!(result.is_err());
    assert!(*shutdown.borrow());
    let failure = cs.store().check_health().unwrap_err().to_string();
    assert!(failure.contains("undo flatfile"), "{failure}");
    fs::remove_dir(obstruction.into_inner().unwrap()).unwrap();
    crash_harness::pause();
}

fn check_chain(cs: &ChainState<Store>, reference: &Fixture) {
    let expected = reference.cs.best_block().unwrap().unwrap();
    assert_eq!(cs.best_block().unwrap().unwrap().hash, expected.hash);
    assert_eq!(cs.best_header().unwrap().unwrap().hash, expected.hash);
    assert_eq!(cs.reorg_fallback().unwrap(), None);
    assert!(!cs
        .store()
        .has_prefix(Column::UnconnectedBlock, &[])
        .unwrap());
    assert_eq!(cs.utxo_stats().unwrap(), reference.cs.utxo_stats().unwrap());
    assert!(
        cs.store().scan_prefix(Column::Utxo, &[]).unwrap()
            == reference.store.scan_prefix(Column::Utxo, &[]).unwrap()
    );
    assert_eq!(cs.height_hash(expected.height + 1).unwrap(), None);
    for height in 100..=expected.height {
        let hash = reference.cs.height_hash(height).unwrap().unwrap();
        assert_eq!(cs.height_hash(height).unwrap(), Some(hash));
        let location = cs.block_location(&hash).unwrap().unwrap();
        let block = Block::consensus_decode(&cs.read_block(location).unwrap()).unwrap();
        assert_eq!(block.header.hash(), hash);
        assert!(cs
            .read_block_undo(&hash, &block.header.prev_block)
            .unwrap()
            .is_some());
    }
}

#[tokio::test]
async fn sigkill_restart_during_reorg() {
    crash_harness::run_child(interrupt);
    for case in ["disconnect", "trial", "undo-error"] {
        let scratch = tempfile::tempdir().unwrap();
        let f = Fixture::new();
        let (_, _, first) = f.old_chain();
        let saved = f.cs.best_block().unwrap().unwrap().hash;
        let a = f.side(f.fork, vec![spend(f.funding, 0, 85_000)], true);
        let b = f.side(a.header.hash(), Vec::new(), true);
        let invalid = case == "trial";
        let txs = if invalid {
            vec![spend([44; 32], 0, 500)]
        } else {
            Vec::new()
        };
        let c = f.side(b.header.hash(), txs, true);
        let mut original = Vec::new();
        for height in 1..=102 {
            let hash = f.cs.height_hash(height).unwrap().unwrap();
            original.push(
                f.cs.read_block(f.cs.block_location(&hash).unwrap().unwrap())
                    .unwrap(),
            );
        }
        let branches = Branches {
            original,
            candidates: [&a, &b, &c].map(|block| block.consensus_encode().unwrap()),
        };
        fs::write(
            scratch.path().join("blocks.json"),
            serde_json::to_vec(&branches).unwrap(),
        )
        .unwrap();
        crash_harness::crash(
            &scratch,
            "reorg::tests::recovery::crash::sigkill_restart_during_reorg",
            case,
        );

        let dir = scratch.path().join("node");
        let (cs, shutdown) = open(&dir);
        let recovered = cs.recover_flatfiles_on_startup().unwrap();
        assert_eq!(
            recovered.block_files_recovered,
            usize::from(case == "undo-error")
        );
        assert_eq!(recovered.undo_files_recovered, 0);
        let stop = if case == "disconnect" {
            first
        } else {
            a.header.hash()
        };
        assert_eq!(cs.best_block().unwrap().unwrap().hash, stop);
        assert_eq!(cs.height_hash(102).unwrap(), None);
        assert_eq!(cs.reorg_fallback().unwrap(), Some(saved));
        assert_eq!(cs.best_header().unwrap().unwrap().hash, c.header.hash());
        assert_eq!(
            cs.has_unconnected_block(&a.header.hash()).unwrap(),
            case == "disconnect"
        );
        assert!(cs.has_unconnected_block(&b.header.hash()).unwrap());
        assert!(cs.block_location(&b.header.hash()).unwrap().is_none());
        assert!(!cs.has_block_undo(&b.header.hash()).unwrap());
        assert!(cs.has_block_undo(&stop).unwrap());

        let settings = Arc::new(Settings {
            policy: Arc::new(f.policy.clone()),
            shutdown,
        });
        let missing = recover(
            &cs,
            &Arc::new(Mutex::new(())),
            &Arc::new(Mutex::new(Mempool::new(1_000_000))),
            &Arc::new(Mutex::new(FeeEstimator::new(1_000))),
            &f.params,
            &f.flags,
            &settings,
            32,
        )
        .await
        .unwrap();
        assert!(missing.is_empty());
        // Run the uninterrupted reference independently, with fresh in-memory state.
        let outcome = f.activation().run(&|| false).unwrap();
        assert_eq!(
            outcome.rejection.as_deref(),
            invalid.then_some("missing input")
        );
        assert_eq!(
            f.cs.best_block().unwrap().unwrap().hash,
            if invalid { saved } else { c.header.hash() }
        );
        assert_eq!(
            cs.header_entry(&c.header.hash())
                .unwrap()
                .unwrap()
                .is_failed(),
            invalid
        );
        check_chain(&cs, &f);
        cs.sync().unwrap();
        drop(cs);
        let (reopened, _shutdown) = open(&dir);
        reopened.recover_flatfiles_on_startup().unwrap();
        check_chain(&reopened, &f);
    }
}
