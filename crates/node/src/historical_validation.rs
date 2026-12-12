//! Full wire blocks from Flux mainnet, starting just after Acadia. Each fixture
//! has the height, display hash and block hex. Keep the original PoW and Merkle
//! checks on the positive cases and isolate each shielded check on the negatives.
use super::*;
use fluxd_chainstate::validation::validate_block_with_txids_and_size;
use fluxd_primitives::transaction::SproutProof;

fn validate(
    pool: &VerifyPool,
    block: &Block,
    height: i32,
    params: &ChainParams,
    flags: &ValidationFlags,
    valid: bool,
) {
    let mut pre_flags = flags.clone();
    pre_flags.check_pow = false;
    pre_flags.check_shielded = false;
    let hash = block.header.hash();
    let (event_tx, rx) = unbounded();
    pool.submit(VerifyJob {
        tx_schedule: TxSchedule::Sequential,
        // Altered transactions change the Merkle root. Only real blocks
        // have valid header solutions. In both cases check the new root.
        compact_pow: valid,
        hash,
        height,
        bytes: Arc::new(block.consensus_encode().unwrap()),
        pre_flags: Arc::new(pre_flags),
        consensus: Arc::new(params.consensus.clone()),
        benchmarking_public_keys: params.fluxnode.benchmarking_public_keys,
        shielded_enabled: flags.check_shielded,
        shielded_params: flags.shielded_params.clone(),
        validation_metrics: None,
        event_tx,
    })
    .unwrap();
    let mut seen = [false; 2];
    for _ in 0..2 {
        match rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            PipelineEvent::Verify(result) => {
                assert!(
                    result.error.is_none(),
                    "prevalidation failed: {:?}",
                    result.error
                );
                assert_eq!(result.hash, hash);
                assert!(result.needs_shielded);
                assert_eq!(result.checked_solution.is_some(), valid);
                seen[0] = true;
            }
            PipelineEvent::Shielded(result) => {
                assert_eq!(result.hash, hash);
                assert_eq!(
                    result.error.map(|(_, class)| class),
                    (!valid).then_some(BlockFailureClass::ConsensusInvalid)
                );
                seen[1] = true;
            }
        }
    }
    assert!(seen.into_iter().all(|s| s));

    // Exercise the serial validation path as well, including the exact
    // distinction between bad shielded data and a header/body mismatch.
    let mut direct = flags.clone();
    direct.check_pow = valid;
    let result =
        validate_block_with_txids_and_size(block, height, &params.consensus, &direct, None);
    if valid {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(ValidationError::Shielded(_))),
            "{result:?}"
        );
    }
}

#[test]
fn checkpoint_mode_verifies_historical_joinsplit_and_sapling() {
    let params = chain_params(Network::Mainnet);
    let dir = tempfile::tempdir().unwrap();
    let keys = Arc::new(load_params(dir.path(), Network::Mainnet).unwrap());
    let pool = VerifyPool::new(VerifySettings {
        verify_workers: 1,
        verify_queue: 4,
        shielded_workers: 1,
        ibd_batch_bytes: 0,
    });
    let mut counts = [0_u32; 5];
    for row in include_str!("../tests/vectors/historical_blocks.txt").lines() {
        let mut fields = row.split_whitespace();
        let height: i32 = fields.next().unwrap().parse().unwrap();
        let hash = fluxd_consensus::params::hash256_from_hex(fields.next().unwrap()).unwrap();
        let block = Block::consensus_decode(&decode_hex(fields.next().unwrap()).unwrap()).unwrap();
        assert_eq!(block.header.hash(), hash);
        assert!(params.consensus.checkpoints.last().unwrap().height > height);
        for shortcut in [true, false] {
            let flags = validation_flags(Arc::clone(&keys), true, shortcut, None);
            validate(&pool, &block, height, &params, &flags, true);
            for (index, tx) in block
                .transactions
                .iter()
                .enumerate()
                .filter(|(_, tx)| tx_needs_shielded(tx))
            {
                let mut reject = |kind: usize, mutate: fn(&mut Transaction)| {
                    let mut changed = block.clone();
                    mutate(&mut changed.transactions[index]);
                    let txids: Vec<_> = changed
                        .transactions
                        .iter()
                        .map(|tx| tx.txid().unwrap())
                        .collect();
                    changed.header.merkle_root = tests::merkle_root(&txids);
                    validate(&pool, &changed, height, &params, &flags, false);
                    counts[kind] += 1;
                };
                if !tx.join_splits.is_empty() {
                    reject(0, |t| t.join_split_sig[0] ^= 1);
                    reject(1, |t| {
                        let SproutProof::Groth(p) = &mut t.join_splits[0].proof else {
                            panic!("expected Groth16")
                        };
                        p[0] ^= 1;
                    });
                }
                if !tx.shielded_spends.is_empty() {
                    reject(2, |t| t.shielded_spends[0].spend_auth_sig[0] ^= 1);
                    reject(3, |t| t.shielded_spends[0].zkproof[0] ^= 1);
                }
                if !tx.shielded_outputs.is_empty() {
                    reject(3, |t| t.shielded_outputs[0].zkproof[0] ^= 1);
                }
                if !tx.shielded_spends.is_empty() || !tx.shielded_outputs.is_empty() {
                    reject(4, |t| t.binding_sig[0] ^= 1);
                }
            }
        }
    }
    assert!(counts.into_iter().all(|n| n >= 2));
}
