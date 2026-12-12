//! Two offline regtest collaterals with retained on-chain authorizations.
use super::*;
use fluxd_chainstate::index::ChainIndex;
use fluxd_chainstate::utxo::{OutPointKey, UtxoEntry};
use fluxd_primitives::encoding::{Encodable, Encoder};
use fluxd_primitives::transaction::FluxnodeDelegates;
use fluxd_storage::{Column, WriteBatch};
use std::sync::Arc;

pub(crate) fn seed(
    chain: &ChainState<crate::Store>,
    store: &Arc<crate::Store>,
    wallet: &Mutex<Wallet>,
    params: &mut ChainParams,
    saved_count: u8,
) {
    assert_eq!(params.network, Network::Regtest);
    crate::ensure_genesis(
        chain,
        params,
        &ValidationFlags::default(),
        None,
        &Mutex::new(()),
    )
    .unwrap();
    params.consensus.upgrades[UpgradeIndex::Kamata.as_usize()].activation_height = 0;
    params.consensus.upgrades[UpgradeIndex::P2ShNodes.as_usize()].activation_height = 0;
    params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;
    let mut batch = WriteBatch::new();
    let genesis = chain.best_block().unwrap().unwrap();
    let mut tip = chain.header_entry(&genesis.hash).unwrap().unwrap();
    tip.height = 150;
    let index = ChainIndex::new(Arc::clone(store));
    index.put_header(&mut batch, &[0x71; 32], &tip);
    index.set_best_block(&mut batch, &[0x71; 32]);
    let mut managed = FluxnodeManagerStore::default();
    let pubkey = |byte| {
        let secret = SecretKey::from_slice(&[byte; 32]).unwrap();
        PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &secret)
            .serialize()
            .to_vec()
    };
    for i in 1..=saved_count {
        managed
            .add_delegate(&format!("Local-{i}"), &hex_encode(&pubkey(i)))
            .unwrap();
    }
    let address = wallet.lock().unwrap().generate_new_address(true).unwrap();
    let utxo = UtxoEntry {
        value: crate::coin_control::CUMULUS_COLLATERAL_ZAT,
        script_pubkey: fluxd_primitives::address_to_script_pubkey(&address, Network::Regtest)
            .unwrap(),
        height: 1,
        tx_version: None,
        is_coinbase: false,
    };
    for (vout, name) in [(1, "First"), (2, "Second")] {
        let op = OutPoint {
            hash: [0x31; 32],
            index: vout,
        };
        let key = OutPointKey::new(&op);
        batch.put(Column::Utxo, key.as_bytes(), utxo.encode());
        batch.put(
            Column::AddressOutpoint,
            fluxd_chainstate::address_index::address_outpoint_key(&utxo.script_pubkey, &op)
                .unwrap(),
            [],
        );
        let mut delegates = Encoder::new();
        FluxnodeDelegates {
            version: FluxnodeDelegates::INITIAL_VERSION,
            kind: FluxnodeDelegates::UPDATE,
            delegate_starting_keys: (0..vout).map(|i| pubkey(0x60 + i as u8)).collect(),
        }
        .consensus_encode(&mut delegates);
        batch.put(
            Column::FluxnodeDelegates,
            key.as_bytes(),
            delegates.into_inner(),
        );
        managed
            .upsert_node(
                &hash256_to_hex(&op.hash),
                vout,
                name,
                None,
                None,
                Network::Regtest,
                false,
                None,
            )
            .unwrap();
    }
    chain.commit_batch(batch).unwrap();
    let _ssp = crate::ssp::ssp_vault_lock().lock().unwrap();
    let wallet = wallet.lock().unwrap();
    managed
        .save_with_wallet(&wallet.data_dir(), &wallet)
        .unwrap();
}
