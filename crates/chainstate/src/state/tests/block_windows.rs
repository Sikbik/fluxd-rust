use super::*;
use fluxd_consensus::params::{Checkpoint, EquihashParams};
use fluxd_storage::overlay::WriteOverlayStore;
use pow_validation::CheckedSolution;

type Store = WriteOverlayStore<MemoryStore>;
const HISTORY_READS: usize = MTP_WINDOW_SIZE + 61;

// Fixed Equihash(48,5) proofs for the coinbases below, with deliberately
// uneven spacing and a different LWMA target at every height.
const PROOFS: [(u32, u32, u8, &str); 8] = [
    (
        1700010884,
        0x200f0f0e,
        56,
        "0e572a5d94def149a334c0920f73d2bd137712d554b174e2d65b9d2096560e02de2729ee",
    ),
    (
        1700011026,
        0x200ee923,
        48,
        "0fc36fbee264c9c1e711a6199ed22bb5ff7f1d725971c5047945c036a394f184b4a14d59",
    ),
    (
        1700011149,
        0x200f0050,
        4,
        "026207f9f109aa018727ddde9b1816ae95b50cd50555d3f6366ffe12e4d4afc9078677fd",
    ),
    (
        1700011226,
        0x200f0379,
        5,
        "0b71cecc138715a55221216b5978ecee5b8b1a48a3fdb7c762e17134e99bf6541dfd3d59",
    ),
    (
        1700011329,
        0x200ed632,
        14,
        "0417c5df112f0e53570e978a9b730f02f9cc29aab77ed536bddd093fd5962e682c4e4130",
    ),
    (
        1700011422,
        0x200ec450,
        60,
        "0dc207b343def972e826d16b3c7279c59f261c6e33bc53d7db01971f30c8c7623da0d19f",
    ),
    (
        1700011596,
        0x200ea7eb,
        33,
        "07afa3d6217bbcd2a825d5dbb823e685337a17628c74d185c547ed6dff251bfaaf6369ba",
    ),
    (
        1700011727,
        0x200ee0c4,
        7,
        "046406851183d13b5d081505c9c73f86997f22cbd6d8249db96b68372b95b0b62fbeb57d",
    ),
];

#[derive(Clone)]
struct Verified {
    block: Block,
    height: i32,
    solution: CheckedSolution,
    bytes: Vec<u8>,
    txids: Vec<Hash256>,
}

impl Verified {
    fn cold(&self, state: &ChainState<Store>, params: &ChainParams) {
        let batch = state
            .connect_block_with_preverified(
                &self.block,
                self.height,
                params,
                &ValidationFlags::default(),
                true,
                Some(&self.txids),
                Some(&PreverifiedFluxnodeSigs::default()),
                Some(&self.solution),
                Some(&ConnectMetrics::default()),
                Some(&self.bytes),
                None,
            )
            .unwrap();
        state.commit_batch(batch).unwrap();
    }

    fn prepare<'a>(
        &self,
        pending: &'a mut PendingBlocks<'_, Store>,
    ) -> Result<PreparedBlock<'a, Store>, ChainStateError> {
        pending.prepare_preverified(
            &self.block,
            self.height,
            &ValidationFlags::default(),
            &self.txids,
            &PreverifiedFluxnodeSigs::default(),
            Some(&self.solution),
            &ConnectMetrics::default(),
            &self.bytes,
        )
    }
}

fn fixture() -> (ChainParams, Vec<Verified>) {
    let mut params = chain_params(Network::Regtest);
    params.consensus.eh_epoch_1 = EquihashParams {
        n: 48,
        k: 5,
        solution_size: 36,
    };
    let mut prev_block = test_hash(91);
    let mut verified = Vec::new();
    for (i, (time, bits, nonce, proof)) in PROOFS.into_iter().enumerate() {
        let height = 91 + i as i32;
        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![1, height as u8],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 10,
                script_pubkey: vec![0x51],
            }],
        );
        let mut header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block,
            merkle_root: coinbase.txid().unwrap(),
            final_sapling_root: [0; 32],
            time,
            bits,
            nonce: [0; 32],
            solution: hex_to_bytes(proof).unwrap(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        header.nonce[0] = nonce;
        prev_block = header.hash();
        let solution = CheckedSolution::verify(&header, height, &params.consensus).unwrap();
        let block = Block {
            header,
            transactions: vec![coinbase],
        };
        let bytes = block.consensus_encode().unwrap();
        let txids = validate_block_with_txids(
            &block,
            height,
            &params.consensus,
            &ValidationFlags::default(),
        )
        .unwrap();
        verified.push(Verified {
            block,
            height,
            solution,
            bytes,
            txids,
        });
    }
    params.consensus.checkpoints = vec![Checkpoint {
        height: 98,
        hash: prev_block,
    }];
    (params, verified)
}

fn seeded(params: &ChainParams, blocks: &[Verified]) -> (tempfile::TempDir, ChainState<Store>) {
    let dir = tempfile::tempdir().unwrap();
    let state = ChainState::new_with_utxo_cache_capacity_and_options(
        Arc::new(Store::new(MemoryStore::new())),
        FlatFileStore::new(dir.path(), 1_000_000).unwrap(),
        FlatFileStore::new_with_prefix(dir.path(), "undo", 1_000_000).unwrap(),
        16,
        ChainStateOptions::standard(),
    );
    state.set_flatfile_sync_on_append(false);
    // Seed a full retarget history ending at a synthetic regtest tip.
    let mut batch = WriteBatch::new();
    for h in 0..=90u8 {
        let mut entry = make_header_entry(
            test_hash(h),
            h.into(),
            1_700_000_000 + u32::from(h) * 120,
            0x200f0f0f,
        );
        entry.status = status_with_block(entry.status);
        if h > 0 {
            entry.skip_hash = test_hash(get_skip_height(h.into()) as u8 + 1);
        }
        state
            .index
            .put_header(&mut batch, &test_hash(h + 1), &entry);
        state
            .index
            .set_height_hash(&mut batch, h.into(), &test_hash(h + 1));
    }
    batch.put(
        Column::Meta,
        VALUE_POOLS_KEY,
        ValuePools::default().encode(),
    );
    state.index.set_best_block(&mut batch, &test_hash(91));
    state.index.set_best_header(&mut batch, &test_hash(91));
    state.commit_batch(batch).unwrap();
    let compact: Vec<_> = blocks
        .iter()
        .map(|v| CompactBlockHeader::from_header(v.block.header.clone()))
        .collect();
    let mut batch = WriteBatch::new();
    let rows = state
        .insert_compact_headers_batch(&compact, &params.consensus, &mut batch)
        .unwrap();
    assert!(rows
        .iter()
        .all(|(_, e)| e.is_compact_header() && !e.has_block()));
    state.commit_batch(batch).unwrap();
    state.store().enable_buffering().unwrap();
    state.header_cache.lock().unwrap().reads = 0;
    (dir, state)
}

#[test]
fn sequential_compact_pow_matches_cold_connections_and_saves_history_reads() {
    let (params, blocks) = fixture();
    let (_cold_dir, cold) = seeded(&params, &blocks);
    let (_warm_dir, warm) = seeded(&params, &blocks);
    let mut pending = warm.pending_blocks(&params);
    for (i, v) in blocks.iter().enumerate() {
        v.cold(&cold, &params);
        v.prepare(&mut pending).unwrap().commit().unwrap();
        for col in Column::ALL {
            assert_eq!(
                cold.store().scan_prefix(col, &[]).unwrap(),
                warm.store().scan_prefix(col, &[]).unwrap(),
                "height {} column {col:?}",
                v.height
            );
        }
        let baseline = cold.header_cache.lock().unwrap().reads;
        let rolling = warm.header_cache.lock().unwrap().reads;
        assert_eq!(baseline - rolling, i * HISTORY_READS);
        eprintln!(
            "height {} cumulative header cache reads, cold {baseline}, rolling {rolling}",
            v.height
        );
    }
}

#[test]
fn rolling_windows_still_check_mtp_bits_parent_and_exact_equihash_header() {
    let (params, blocks) = fixture();
    let sibling = test_hash(200);
    let reject = |bad: &Verified| {
        let (_dir, state) = seeded(&params, &blocks);
        // Install a sibling before warming the windows, so a generation
        // change cannot mask a missing parent-hash comparison.
        let mut batch = WriteBatch::new();
        let other = make_header_entry(
            test_hash(91),
            91,
            1_700_000_000 + 85 * 120 + 1,
            blocks[0].block.header.bits,
        );
        state.index.put_header(&mut batch, &sibling, &other);
        state.commit_batch(batch).unwrap();
        let mut pending = state.pending_blocks(&params);
        blocks[0].prepare(&mut pending).unwrap().commit().unwrap();
        let err = bad
            .prepare(&mut pending)
            .err()
            .expect("invalid block accepted");
        assert_eq!(state.best_block().unwrap().unwrap().height, 91);
        let before = state.header_cache.lock().unwrap().reads;
        blocks[1].prepare(&mut pending).unwrap().commit().unwrap();
        assert!(state.header_cache.lock().unwrap().reads - before >= HISTORY_READS);
        err
    };
    let mut early = blocks[1].clone();
    early.block.header.time = 1_700_000_000 + 86 * 120; // Exactly MTP.
    assert!(matches!(
        reject(&early),
        ChainStateError::InvalidHeader("block timestamp too early")
    ));

    // The same timestamp passes the sibling's earlier MTP. That branch
    // needs a different target, even though the parent height is identical.
    early.block.header.prev_block = sibling;
    assert!(matches!(
        reject(&early),
        ChainStateError::InvalidHeader("unexpected difficulty bits")
    ));

    let mut wrong_bits = blocks[1].clone();
    wrong_bits.block.header.bits ^= 1;
    assert!(matches!(
        reject(&wrong_bits),
        ChainStateError::InvalidHeader("unexpected difficulty bits")
    ));

    // Height 93 has a different parent and target. Use its own history
    // before the existing tip check routes it to fork recovery.
    assert!(matches!(
        reject(&blocks[2]),
        ChainStateError::InvalidHeader("block does not extend best block tip")
    ));

    // This nonce still meets the target but the proof is for the original hash.
    let mut changed = blocks[1].clone();
    changed.block.header.nonce[1] = 49;
    assert!(matches!(
        reject(&changed),
        ChainStateError::Validation(ValidationError::Pow(pow_validation::PowError::Equihash(
            fluxd_pow::equihash::EquihashError::InvalidSolution
        )))
    ));
}

#[test]
fn aborted_or_interleaved_writes_never_publish_history() {
    let (params, blocks) = fixture();
    let (_dir, state) = seeded(&params, &blocks);
    let mut pending = state.pending_blocks(&params);
    blocks[0].prepare(&mut pending).unwrap().commit().unwrap();
    drop(blocks[1].prepare(&mut pending).unwrap());
    let reads = || state.header_cache.lock().unwrap().reads;
    let before = reads();
    let ready = blocks[1].prepare(&mut pending).unwrap();
    assert!(reads() - before >= HISTORY_READS);
    state.commit_batch(WriteBatch::new()).unwrap();
    ready.commit().unwrap();
    let before = reads();
    blocks[2].prepare(&mut pending).unwrap().commit().unwrap();
    assert!(reads() - before >= HISTORY_READS);

    // Disconnecting and restoring the same tip must still force a fresh walk.
    let tip = blocks[2].block.header.hash();
    state
        .commit_batch(state.disconnect_block(&tip).unwrap())
        .unwrap();
    blocks[2].cold(&state, &params);
    let before = reads();
    blocks[3].prepare(&mut pending).unwrap().commit().unwrap();
    assert!(reads() - before >= HISTORY_READS);
    let mut batch = WriteBatch::new();
    state.index.delete_header(&mut batch, &test_hash(60));
    state.commit_batch(batch).unwrap();
    assert!(matches!(
        blocks[4].prepare(&mut pending),
        Err(ChainStateError::MissingHeader)
    ));
}

#[test]
fn failed_publication_stops_window_reuse() {
    let (params, blocks) = fixture();
    let (_dir, state) = seeded(&params, &blocks);
    let mut pending = state.pending_blocks(&params);
    blocks[0].prepare(&mut pending).unwrap().commit().unwrap();
    let ready = blocks[1].prepare(&mut pending).unwrap();
    state.store().durability().fail("injected failure");
    assert!(matches!(ready.commit(), Err(ChainStateError::Store(_))));
    assert!(matches!(
        blocks[2].prepare(&mut pending),
        Err(ChainStateError::Store(_))
    ));
}

// Optional timing check. Count assertions above are independent of host load.
#[test]
#[ignore = "small release benchmark, run with --release --ignored --nocapture"]
fn time_compact_pow_connections() {
    let (params, blocks) = fixture();
    let mut times = [Vec::new(), Vec::new()];
    for i in 0..210 {
        for path in [i % 2, 1 - i % 2] {
            let (_dir, state) = seeded(&params, &blocks);
            let mut pending = state.pending_blocks(&params);
            let mut elapsed = Duration::ZERO;
            for (n, v) in blocks.iter().enumerate() {
                let start = Instant::now();
                if path == 0 {
                    v.cold(&state, &params);
                } else {
                    v.prepare(&mut pending).unwrap().commit().unwrap();
                }
                if n != 0 {
                    elapsed += start.elapsed();
                }
            }
            if i >= 10 {
                times[path].push(elapsed / (blocks.len() as u32 - 1));
            }
        }
    }
    for (path, mut results) in ["cold", "rolling"].into_iter().zip(times) {
        results.sort_unstable();
        eprintln!(
            "{path} connect and commit per block, p25 {:?}, median {:?}, p75 {:?}",
            results[50], results[100], results[150]
        );
    }
}
