//! Connect a real signed initial confirmation and updates with a repeated collateral.
use super::super::publication_tests::{test_state, TestStore};
use super::*;
use fluxd_primitives::merkleblock::PartialMerkleTree;
use fluxd_primitives::transaction::FLUXNODE_TX_UPGRADEABLE_VERSION;

const HEIGHT: i32 = 210;
const KEYS: [TimedPublicKey; 1] = [TimedPublicKey {
    key: "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
    valid_from: 0,
}];

fn signed_confirm(record: &FluxnodeRecord, id: u32) -> Transaction {
    let secp = Secp256k1::signing_only();
    let mut tx = make_tx(vec![], vec![]);
    let mut c = FluxnodeConfirmTx {
        collateral: record.collateral.clone(),
        sig_time: 1_700_000_000 + id,
        benchmark_tier: 1,
        benchmark_sig_time: 1_700_000_001 + id,
        update_type: u8::from(record.status == FluxnodeStatus::Confirmed),
        ip: format!("192.0.2.{}:16125", id + 1),
        ip_raw: None,
        sig: vec![],
        benchmark_sig: vec![],
    };
    let sign = |msg: Vec<u8>, n| {
        encode_compact(
            &secp.sign_ecdsa_recoverable(
                &Message::from_digest(signed_message_hash(&msg)),
                &make_test_secret_key(n),
            ),
            true,
        )
        .to_vec()
    };
    c.sig = sign(fluxnode_confirm_message(&c), 2);
    c.benchmark_sig = sign(fluxnode_benchmark_message(&c), 1);
    if id.is_multiple_of(2) {
        tx.version = FLUXNODE_TX_VERSION;
        tx.fluxnode = Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(c)));
    } else {
        tx.version = FLUXNODE_TX_UPGRADEABLE_VERSION;
        tx.fluxnode = Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c)));
    }
    tx
}

#[test]
fn repeated_confirm_reads_only_the_fallback_record_and_round_trips_undo() {
    let (_dir, state) = test_state(TestStore::default());
    let op = make_test_secret_key(2)
        .public_key(&Secp256k1::signing_only())
        .serialize();
    let id = fluxd_fluxnode::storage::dedupe_key(&op);
    let mut params = chain_params(Network::Regtest);
    params.fluxnode.benchmarking_public_keys = &KEYS;
    let mut seed = WriteBatch::new();
    let prev = [0x91; 32];
    let mut parent = make_header_entry([0; 32], HEIGHT - 1, 1_699_999_970, 0x207fffff);
    parent.status = status_with_block(parent.status);
    state.index.put_header(&mut seed, &prev, &parent);
    state.index.set_best_block(&mut seed, &prev);
    state.index.set_height_hash(&mut seed, HEIGHT - 1, &prev);
    seed.put(
        Column::Meta,
        VALUE_POOLS_KEY,
        ValuePools::default().encode(),
    );
    seed.put(Column::FluxnodeKey, id.0, op);
    let mut original = vec![];
    let mut txs = vec![make_tx(
        vec![TxIn {
            prevout: OutPoint::null(),
            script_sig: vec![2, 210, 0],
            sequence: u32::MAX,
        }],
        vec![TxOut {
            value: fluxnode_subsidy(
                HEIGHT,
                block_subsidy(HEIGHT, &params.consensus),
                1,
                &params.consensus,
            ),
            script_pubkey: p2pkh_script_for_pubkey(&op),
        }],
    )];
    for i in 0..2u32 {
        let p = OutPoint {
            hash: fluxd_primitives::hash::sha256d(&i.to_le_bytes()),
            index: i % 4,
        };
        let initial = i == 0;
        let r = FluxnodeRecord {
            collateral: p.clone(),
            status: if initial {
                FluxnodeStatus::Started
            } else {
                FluxnodeStatus::Confirmed
            },
            tier: 1,
            start_height: if initial { 207 } else { 120 },
            confirmed_height: if initial { 0 } else { 125 },
            last_confirmed_height: if initial { 0 } else { 160 },
            last_paid_height: if initial { 0 } else { 150 },
            collateral_value: 1_000 * COIN,
            operator_pubkey: id,
            collateral_pubkey: Some(id),
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };

        let key = outpoint_key_bytes(&p);
        seed.put(Column::Fluxnode, key.as_bytes(), r.encode());
        state.utxos.put(
            &mut seed,
            &p,
            &UtxoEntry {
                value: r.collateral_value,
                script_pubkey: p2pkh_script_for_pubkey(&op),
                height: 0,
                tx_version: None,
                is_coinbase: false,
            },
        );
        txs.push(signed_confirm(&r, i));
        original.push(r);
    }

    // A second update for the same collateral must take the original
    // store path, even when signature validation ran ahead of connect.
    txs.push(signed_confirm(&original[1], 2));
    let ids: Vec<_> = txs.iter().map(|tx| tx.txid().unwrap()).collect();
    let header = BlockHeader {
        version: CURRENT_VERSION,
        prev_block: prev,
        merkle_root: PartialMerkleTree::from_txids(&ids, &vec![false; ids.len()])
            .unwrap()
            .extract_matches()
            .unwrap()
            .0,
        final_sapling_root: [0; 32],
        time: 1_700_000_030,
        bits: 0x207fffff,
        nonce: [0; 32],
        solution: vec![],
        nodes_collateral: OutPoint::null(),
        block_sig: vec![],
    };
    state.index.put_header(
        &mut seed,
        &header.hash(),
        &make_header_entry(prev, HEIGHT, header.time, header.bits),
    );
    seed.put(
        Column::BlockHeader,
        header.hash(),
        header.consensus_encode(),
    );
    state.index.set_best_header(&mut seed, &header.hash());
    state.commit_batch(seed).unwrap();
    let block = Block {
        header,
        transactions: txs,
    };
    let sigs = preverify_block_fluxnode_sigs(&block, &ids, &KEYS);
    let loc = state
        .blocks
        .append(&block.consensus_encode().unwrap())
        .unwrap();

    let hash = block.header.hash();
    let mut reference = WriteBatch::new();
    for tx in &block.transactions[1..] {
        apply_fluxnode_tx(
            state.store.as_ref(),
            &mut reference,
            tx,
            HEIGHT as u32,
            None,
        )
        .unwrap()
        .unwrap();
    }
    let mut last = match reference.iter().last().unwrap() {
        WriteOp::Put { value, .. } => FluxnodeRecord::decode(value.as_slice()).unwrap(),
        _ => unreachable!(),
    };
    last.last_paid_height = HEIGHT as u32;
    reference.put(
        Column::Fluxnode,
        outpoint_key_bytes(&last.collateral).as_bytes(),
        last.encode(),
    );
    let rows = |batch: &WriteBatch| {
        batch
            .iter()
            .filter_map(|op| match op {
                WriteOp::Put {
                    column: Column::Fluxnode,
                    key,
                    value,
                } => Some((key.as_slice().to_vec(), value.as_slice().to_vec())),
                WriteOp::Delete {
                    column: Column::Fluxnode,
                    ..
                } => panic!("unexpected removal"),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let expected = rows(&reference);
    assert_eq!(expected.len(), 4);
    for signatures in [Some(&sigs), None] {
        drop(state.payments_cache().unwrap());
        state.store.record_reads.store(0, AtomicOrdering::Relaxed);
        let batch = state
            .connect_block_with_preverified(
                &block,
                HEIGHT,
                &params,
                &ValidationFlags::default(),
                true,
                Some(&ids),
                signatures,
                None,
                None,
                None,
                Some(loc),
            )
            .unwrap();
        assert_eq!(state.store.record_reads.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(rows(&batch), expected);
        state.commit_batch(batch).unwrap();
        let undo = state.read_block_undo(&hash, &prev).unwrap().unwrap();
        assert_eq!(undo.fluxnode_extra.len(), original.len());
        for record in &original {
            let before = undo
                .fluxnode_extra
                .iter()
                .find(|item| item.collateral == record.collateral)
                .unwrap();
            assert_eq!(before.prev.as_ref(), Some(record));
        }
        state
            .commit_batch(state.disconnect_block(&hash).unwrap())
            .unwrap();
        for record in &original {
            assert_eq!(
                state.fluxnode_record(&record.collateral).unwrap().as_ref(),
                Some(record)
            );
        }
    }
}
