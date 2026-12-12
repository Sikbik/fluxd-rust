use super::*;

#[test]
fn managed_delegate_arguments_distinguish_defaults_from_revocation() {
    assert_eq!(parse_optional_delegate_selection(None).unwrap(), None);
    assert_eq!(
        parse_optional_delegate_selection(Some(&Value::Null)).unwrap(),
        None
    );
    assert_eq!(
        parse_optional_delegate_selection(Some(&json!([]))).unwrap(),
        Some(vec![])
    );
    for invalid in [json!([""]), json!(["  "]), json!(["OpsBot", null])] {
        assert_eq!(
            parse_optional_delegate_selection(Some(&invalid))
                .unwrap_err()
                .code,
            RPC_INVALID_PARAMETER
        );
    }
}

#[test]
fn managed_fluxnodes_keep_offline_delegates_unless_revoked() {
    check_managed_starts(vec![], false);
    check_managed_starts(vec![Value::Null], false);
    check_managed_starts(vec![json!([])], true);
}

fn check_managed_starts(selection: Vec<Value>, revoke: bool) {
    let (chain, mut params, dir, store) =
        regtest_store_with_options(fluxd_chainstate::state::ChainStateOptions::standard());
    let wallet = Mutex::new(Wallet::load_or_create(&dir, Network::Regtest).unwrap());
    crate::fluxnode_manager::start_fixture::seed(&chain, &store, &wallet, &mut params, 0);
    let mempool = Mutex::new(Mempool::new(1024 * 1024));
    let policy = MempoolPolicy::standard(1_000, true);
    let metrics = MempoolMetrics::default();
    let fees = Mutex::new(FeeEstimator::new(1_000));
    let flags = ValidationFlags::default();
    let (announce, _rx) = broadcast::channel(16);

    let list = rpc_listmanagedfluxnodes(&chain, &mempool, &wallet, vec![], &params).unwrap();
    let nodes = list["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    for node in nodes {
        assert_eq!(node["can_start"], true);
        assert_eq!(node["on_chain_delegates_count"], node["vout"]);
    }
    let first = rpc_startmanagedfluxnode(
        &chain,
        &wallet,
        &mempool,
        &policy,
        &metrics,
        &fees,
        &flags,
        [vec![json!("First")], selection.clone()].concat(),
        &params,
        &announce,
    )
    .unwrap();
    let batch = rpc_startallmanagedfluxnodes(
        &chain, &wallet, &mempool, &policy, &metrics, &fees, &flags, selection, &params, &announce,
    )
    .unwrap();
    assert_eq!(batch["total"], 1);
    let pool = mempool.lock().unwrap();
    for result in [&first, &batch["results"][0]] {
        assert_eq!(result["started"], true, "{result}");
        assert_eq!(result["delegates_used"], json!([]));
        let id = hash256_from_hex(result["start_txid"].as_str().unwrap()).unwrap();
        let Some(FluxnodeTx::V6(FluxnodeTxV6::Start(start))) = &pool.get(&id).unwrap().tx.fluxnode
        else {
            panic!("expected a v6 START");
        };
        assert_eq!(start.using_delegates, revoke);
        if revoke {
            let update = start.delegates.as_ref().unwrap();
            assert_eq!(update.kind, FluxnodeDelegates::UPDATE);
            assert!(update.delegate_starting_keys.is_empty());
        } else {
            assert!(start.delegates.is_none());
        }
    }
    fs::remove_dir_all(dir).unwrap();
}
