use super::*;
use crate::pq_vault::PqVaultStore;
use crate::ssp::PqVaultRecord;

/// Reproduce the records and wallet scripts left by earlier releases.
pub(in crate::rpc) fn legacy_hash_vault(
    wallet: &Mutex<Wallet>,
    network: Network,
    multisig: bool,
) -> PqVaultRecord {
    let _pq = crate::pq_vault::pq_vault_lock().lock().unwrap();
    let _ssp = crate::ssp::ssp_vault_lock().lock().unwrap();
    let mut guard = wallet.lock().unwrap();
    guard.require_unlocked_mut().unwrap();
    let dir = guard.data_dir();
    let mut store = PqVaultStore::load_or_create_with_wallet(&dir, &guard).unwrap();
    let record = if multisig {
        store
            .allocate_deterministic_multisig(network, unix_now_secs())
            .unwrap()
            .1
    } else {
        store
            .allocate_deterministic_single(network, unix_now_secs())
            .unwrap()
            .1
    };
    store.save_with_wallet(&dir, &guard).unwrap();
    guard
        .import_redeem_script(bytes_from_hex(&record.redeem_script_hex).unwrap())
        .unwrap();
    record
}

/// An explicit recovery count reaches the replacement guard even without a matching deposit.
pub(in crate::rpc) fn recover_different_seed<S: fluxd_storage::KeyValueStore>(
    chain: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    network: Network,
) -> Result<PqRecoverSummary, String> {
    recover_pq_vaults_from_seed(
        chain,
        mempool,
        wallet,
        Some(&"55".repeat(32)),
        1,
        1,
        network,
    )
}

#[test]
fn getpqseed_backs_up_legacy_entropy_without_resizing_it() {
    let dir = tempfile::tempdir().unwrap();
    let wallet = Mutex::new(Wallet::load_or_create(dir.path(), Network::Regtest).unwrap());
    for (len, word_count) in [(16, 12), (64, 0)] {
        let store = PqVaultStore::from_seed_for_recovery(&vec![0x4a; len]).unwrap();
        store
            .save_with_wallet(dir.path(), &wallet.lock().unwrap())
            .unwrap();
        let args = vec![Value::Null, Value::Null, json!(true)];
        let backup = rpc_getpqseed(&wallet, args).unwrap();
        assert!(backup["masterSeedHex"] == store.master_seed_hex);
        assert_eq!(backup["words"].as_array().unwrap().len(), word_count);
        if word_count == 0 {
            assert!(backup["mnemonic"].is_null());
        } else {
            let phrase = backup["mnemonic"].as_str().unwrap();
            assert!(crate::pq_vault::parse_pq_seed_input(phrase).unwrap() == vec![0x4a; len]);
        }
    }
}

#[test]
fn retired_hash_vault_rpcs_are_absent_and_empty_reads_leave_no_sidecar() {
    let (chain, params, dir, store) = setup_regtest_chainstate_store();
    let wallet = Arc::new(Mutex::new(
        Wallet::load_or_create(&dir, params.network).unwrap(),
    ));
    let ctx = RpcContext {
        chainstate: Arc::new(chain),
        store,
        write_lock: Arc::new(Mutex::new(())),
        mempool: Arc::new(Mutex::new(Mempool::new(1024 * 1024))),
        mempool_policy: Arc::new(MempoolPolicy::standard(1_000, true)),
        mempool_metrics: Arc::new(MempoolMetrics::default()),
        header_metrics: Arc::new(HeaderMetrics::default()),
        fee_estimator: Arc::new(Mutex::new(FeeEstimator::new(1_000))),
        tx_confirm_target: 2,
        mempool_flags: ValidationFlags::default(),
        miner_address: None,
        chain_params: params,
        data_dir: dir.clone(),
        export_dir: None,
        params_dir: dir.clone(),
        net_totals: Arc::new(NetTotals::default()),
        peer_registry: Arc::new(PeerRegistry::default()),
        header_peer_book: Arc::new(HeaderPeerBook::default()),
        addr_book: Arc::new(AddrBook::default()),
        added_nodes: Arc::new(Mutex::new(HashSet::new())),
        tx_announce: broadcast::channel(8).0,
        wallet,
        watchtower: Arc::new(crate::watchtower::WatchtowerEngine::load_or_new(
            dir.clone(),
            crate::watchtower::WatchtowerConfig::default(),
        )),
        assumeutxo_mismatch: Arc::new(AtomicBool::new(false)),
        assumeutxo_bg_health: Arc::new(crate::assumeutxo_bg::AssumeUtxoBgHealth::default()),
        shutdown_tx: watch::channel(false).0,
        shutdown_after_reply: AtomicBool::new(false),
    };
    let call = |method, params| dispatch_method(method, params, &ctx);
    let help = call("help", vec![]).unwrap();
    for method in ["createpqvault", "createpqmultisigvault", "alignpqtohd"] {
        assert!(!help.as_array().unwrap().contains(&json!(method)));
        assert_eq!(
            call("help", vec![json!(method)]).unwrap_err().code,
            RPC_METHOD_NOT_FOUND
        );
        assert_eq!(call(method, vec![]).unwrap_err().code, RPC_METHOD_NOT_FOUND);
    }
    for method in [
        "spendpqvault",
        "spendpqmultisigvault",
        "getpqseed",
        "recoverpqvaults",
        "listpqvaults",
        "createpqinheritancevault",
        "createpqclawbackvault",
        "importpqtimelockvault",
        "listpqtimelockvaults",
        "spendpqtimelockvault",
        "checkpqvaultalarms",
    ] {
        assert!(call("help", vec![json!(method)]).is_ok(), "{method}");
    }
    assert_eq!(
        call("gethdinfo", vec![]).unwrap()["pq_vault_seed_status"],
        "absent"
    );
    assert_eq!(
        call("listpqvaults", vec![json!(true)]).unwrap()["vaults"],
        json!([])
    );
    let opt_in = vec![json!(false), json!(false), json!(true)];
    assert_eq!(
        call("getpqseed", opt_in).unwrap_err().code,
        RPC_WALLET_ERROR
    );
    for seed in [Value::Null, json!("55".repeat(32))] {
        let scan = call("recoverpqvaults", vec![seed, json!(2)]).unwrap();
        assert_eq!(scan["recoveredCount"], 0);
    }
    assert!(!PqVaultStore::path_for(&dir).exists());
    assert!(crate::pq_vault::pq_vault_backup_paths(&dir)
        .unwrap()
        .is_empty());
    drop(ctx);
    fs::remove_dir_all(dir).unwrap();
}
