use super::tests::legacy_vaults::{
    fund_incoming_seed_without_index, legacy_hash_vault, recover_different_seed,
};
use super::*;
use crate::pq_vault::PqVaultStore;
use crate::tests::{build_coinbase_tx, connect_regtest_block};
use fluxd_chainstate::flatfiles::FlatFileStore;
use fluxd_chainstate::index_readiness::IndexCoverage;
use fluxd_chainstate::state::ChainStateOptions;
use fluxd_consensus::params::chain_params;
use fluxd_storage::memory::MemoryStore;
use fluxd_storage::{Column, KeyValueStore};

#[test]
fn enabling_explorer_on_standard_history_refuses_incomplete_indexes_and_guards_funds() {
    let dir = tempfile::tempdir().unwrap();
    let blocks = dir.path().join("blocks");
    let params = chain_params(Network::Regtest);
    let store = Arc::new(MemoryStore::new());
    let open = |opts| {
        ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            FlatFileStore::new(&blocks, 10_000_000).unwrap(),
            FlatFileStore::new_with_prefix(&blocks, "undo", 10_000_000).unwrap(),
            512,
            opts,
        )
    };
    let wallet = Mutex::new(Wallet::load_or_create(dir.path(), params.network).unwrap());
    let mempool = Mutex::new(Mempool::new(1_000_000));
    let vault = legacy_hash_vault(&wallet, params.network, false);
    let script = address_to_script_pubkey(&vault.address, params.network).unwrap();
    let coinbase = build_coinbase_tx(1, &params, script.clone());
    let funded = coinbase.vout[0].value;
    assert!(funded > 0);
    let txid = coinbase.txid().unwrap();
    {
        let standard = open(ChainStateOptions::standard());
        crate::ensure_genesis(
            &standard,
            &params,
            &ValidationFlags::default(),
            None,
            &Mutex::new(()),
        )
        .unwrap();
        connect_regtest_block(&standard, &params, 1, vec![coinbase]);
        assert_eq!(rpc_getindexinfo(&standard, vec![]).unwrap(), json!({}));
    }
    let chain = open(ChainStateOptions {
        block_filter_index: true,
        ..ChainStateOptions::full()
    });
    let info = rpc_getindexinfo(&chain, vec![]).unwrap();
    for index in SecondaryIndex::ALL {
        assert_eq!(info[index.name()]["synced"], false);
        assert_eq!(info[index.name()]["best_block_height"], -1);
    }
    let address = json!(vault.address);
    let id = json!(hash256_to_hex(&txid));
    for result in [
        rpc_getaddressutxos(&chain, vec![address.clone()], &params),
        rpc_getaddressbalance(&chain, vec![address.clone()], &params),
        rpc_getaddressdeltas(&chain, vec![address.clone()], &params),
        rpc_getaddresstxids(&chain, vec![address], &params),
        rpc_getblockfilter(&chain, vec![json!(1)]),
        rpc_getblockhashes(&chain, vec![json!(u32::MAX), json!(0)]),
        rpc_getspentinfo(&chain, vec![id.clone(), json!(0)]),
        rpc_getrawtransaction(&chain, &mempool, vec![id.clone()], &params),
        rpc_gettxoutproof(&chain, vec![json!([id])]),
    ] {
        let err = result.unwrap_err();
        assert_eq!(err.code, RPC_MISC_ERROR);
        assert!(err.message.contains("--reindex-"));
    }
    assert!(rpc_verifychain(&chain, vec![json!(5)]).is_err());
    let scripts = [script.clone()];
    let rows = collect_wallet_utxos(&chain, &mempool, &scripts, true).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].value, funded);
    assert!(rows[0].is_coinbase);
    assert_eq!(
        confirmed_chainstate_utxos_for_scripts(&chain, &scripts).unwrap()[&script],
        (1, funded)
    );
    assert_eq!(
        check_pq_sibling_confirmed_utxos(&chain, &script, &OutPoint::null()).unwrap(),
        (1, funded)
    );
    let vault_path = PqVaultStore::path_for(dir.path());
    let before = fs::read(&vault_path).unwrap();
    let owned = || {
        pq_vaults_owned_zat(
            &chain,
            &mempool,
            std::slice::from_ref(&vault),
            params.network,
        )
    };
    assert_eq!(owned().unwrap(), funded);
    // Exercise the replacement guard with a real match in the unindexed
    // UTXO set. An empty scan now returns before it could change the seed.
    fund_incoming_seed_without_index(&chain, params.network);
    let replace = || recover_different_seed(&chain, &mempool, &wallet, params.network);
    assert!(replace().unwrap_err().contains("vaults still hold"));
    assert!(fs::read(&vault_path).unwrap() == before);

    // A failed authoritative scan must not be interpreted as a zero balance.
    store.put(Column::Utxo, &[0x51; 36], &[0]).unwrap();
    assert!(owned().unwrap_err().contains("invalid UTXO entry"));
    assert!(replace().unwrap_err().contains("invalid UTXO entry"));
    assert!(fs::read(&vault_path).unwrap() == before);
}

#[test]
fn populated_legacy_columns_cannot_answer_queries_without_coverage() {
    let (chain, params, dir) = super::tests::setup_regtest_chainstate();
    let tip = chain.best_block().unwrap().unwrap();
    let txid = crate::build_genesis_block(&params).unwrap().transactions[0]
        .txid()
        .unwrap();
    assert!(chain.tx_location(&txid).unwrap().is_some());
    IndexCoverage::invalidate(chain.store(), &tip, &SecondaryIndex::ALL).unwrap();
    assert!(chain.store().get(Column::TxIndex, &txid).unwrap().is_some());
    assert!(chain.tx_location(&txid).unwrap().is_none());
    let mempool = Mutex::new(Mempool::new(1_000_000));
    assert_eq!(
        rpc_getrawtransaction(
            &chain,
            &mempool,
            vec![json!(hash256_to_hex(&txid))],
            &params
        )
        .unwrap_err()
        .code,
        RPC_MISC_ERROR
    );
    assert_eq!(
        rpc_getindexinfo(&chain, vec![json!("txindex")]).unwrap()["txindex"]["synced"],
        false
    );
    assert!(crate::wallet::check_address_reuse(&chain, &[0x51]).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_history_request_fails_before_import_but_standard_watch_import_works() {
    let (chain, params, dir) = super::tests::setup_regtest_chainstate();
    let tip = chain.best_block().unwrap().unwrap();
    IndexCoverage::invalidate(chain.store(), &tip, &[SecondaryIndex::Address]).unwrap();
    let wallet = Mutex::new(Wallet::load_or_create(&dir, params.network).unwrap());
    let script = crate::tests::p2pkh_script([0x42; 20]);
    let hex = json!(crate::ssp::hex_encode(&script));
    let err = rpc_importaddress(
        &chain,
        &wallet,
        vec![hex.clone(), Value::Null, json!(true)],
        &params,
    )
    .unwrap_err();
    assert!(err.message.contains("--reindex-addressindex"));
    assert!(!wallet.lock().unwrap().script_pubkey_is_watchonly(&script));
    rpc_importaddress(&chain, &wallet, vec![hex], &params).unwrap();
    assert!(wallet.lock().unwrap().script_pubkey_is_watchonly(&script));
    assert!(rpc_rescanblockchain(&chain, &wallet, vec![]).is_err());
    fs::remove_dir_all(dir).unwrap();
}
