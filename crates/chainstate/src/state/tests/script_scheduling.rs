use super::*;
use crate::validation::ValidationMetrics;
use fluxd_primitives::merkleblock::PartialMerkleTree;
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};

fn signed_block(
    state: &ChainState<MemoryStore>,
    params: &mut ChainParams,
    counts: &[usize],
) -> Block {
    let secp = Secp256k1::new();
    let key = make_test_secret_key(12);
    let pubkey = key.public_key(&secp).serialize();
    let script = p2pkh_script_for_pubkey(&pubkey);
    let branch_id = current_epoch_branch_id(0, &params.consensus.upgrades);
    let mut seed = WriteBatch::new();
    let mut transactions = Vec::new();
    for (index, count) in std::iter::once(0).chain(counts.iter().copied()).enumerate() {
        let mut tx = make_tx(
            Vec::new(),
            vec![TxOut {
                value: count as i64 * COIN,
                script_pubkey: script.clone(),
            }],
        );
        if network_upgrade_active(0, &params.consensus.upgrades, UpgradeIndex::Acadia) {
            tx.f_overwintered = true;
            tx.version = 4;
            tx.version_group_id = SAPLING_VERSION_GROUP_ID;
        }
        if index == 0 {
            tx.vin.push(TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0, 0],
                sequence: u32::MAX,
            });
        }
        for i in 0..count {
            let prevout = OutPoint {
                hash: test_hash(index as u8),
                index: i as u32,
            };
            let coin = UtxoEntry {
                value: COIN + i as i64,
                script_pubkey: script.clone(),
                height: 0,
                tx_version: None,
                is_coinbase: false,
            };
            state.utxos.put(&mut seed, &prevout, &coin);
            tx.vin.push(TxIn {
                prevout,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            });
        }
        for i in 0..count {
            let hash = signature_hash(
                &tx,
                Some(i),
                &script,
                COIN + i as i64,
                SighashType(SIGHASH_ALL),
                branch_id,
            )
            .unwrap();
            let sig = secp
                .sign_ecdsa(&Message::from_digest(hash), &key)
                .serialize_der();
            let bytes = &mut tx.vin[i].script_sig;
            bytes.push((sig.len() + 1) as u8);
            bytes.extend_from_slice(&sig);
            bytes.extend_from_slice(&[SIGHASH_ALL as u8, pubkey.len() as u8]);
            bytes.extend_from_slice(&pubkey);
        }
        transactions.push(tx);
    }
    state.commit_batch(seed).unwrap();
    let txids: Vec<_> = transactions.iter().map(|tx| tx.txid().unwrap()).collect();
    let tree = PartialMerkleTree::from_txids(&txids, &vec![false; txids.len()]).unwrap();
    let mut header = BlockHeader {
        version: CURRENT_VERSION,
        prev_block: [0; 32],
        merkle_root: tree.extract_matches().unwrap().0,
        final_sapling_root: sapling_empty_root_hash(),
        time: params.consensus.genesis_time,
        bits: block_bits_from_params(&params.consensus),
        nonce: [0; 32],
        solution: Vec::new(),
        nodes_collateral: OutPoint::null(),
        block_sig: Vec::new(),
    };
    for nonce in 0u32..10_000 {
        header.nonce[..4].copy_from_slice(&nonce.to_le_bytes());
        params.consensus.hash_genesis_block = header.hash();
        if pow_validation::validate_pow_header(&header, 0, &params.consensus).is_ok() {
            return Block {
                header,
                transactions,
            };
        }
    }
    panic!("no regtest genesis nonce");
}

#[test]
fn signed_inputs_keep_their_transaction_and_spent_output_across_schedules() {
    for (sapling, counts) in [
        (false, &[2][..]),
        (true, &[1]),
        (true, &[3]),
        (true, &[1, 3]),
        (true, &[1; 7]),
        (true, &[1; 8]),
        (true, &[1, 3, 1, 2, 2, 1, 1, 3]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let state = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path().join("blocks"), 1_000_000).unwrap(),
            FlatFileStore::new(dir.path().join("undo"), 1_000_000).unwrap(),
        );
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        if sapling {
            params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height = 0;
        }
        let block = signed_block(&state, &mut params, counts);
        let metrics = Arc::new(ValidationMetrics::default());
        let flags = ValidationFlags {
            check_pow: true,
            check_pon: true,
            check_script: true,
            check_shielded: true,
            metrics: Some(metrics.clone()),
            ..Default::default()
        };
        state
            .validate_block_proposal(&block, 0, &params, &flags, None)
            .unwrap();

        // Change only the final spent output. The header and transaction commitments stay valid.
        let last = block.transactions.last().unwrap();
        let prevout = &last.vin.last().unwrap().prevout;
        let mut coin = state.utxo_entry(prevout).unwrap().unwrap();
        if sapling {
            coin.value += 1;
        } else {
            coin.script_pubkey[3] ^= 1;
        }
        let mut batch = WriteBatch::new();
        state.utxos.put(&mut batch, prevout, &coin);
        state.commit_batch(batch).unwrap();
        let err = state
            .connect_block(&block, 0, &params, &flags, false, None, None, None, None)
            .unwrap_err();
        assert!(matches!(
            err,
            ChainStateError::Validation(ValidationError::InvalidTransaction(
                "script validation failed"
            ))
        ));
        assert_eq!(metrics.snapshot().script_blocks, 2);
        assert!(state.best_block().unwrap().is_none());
    }
}
