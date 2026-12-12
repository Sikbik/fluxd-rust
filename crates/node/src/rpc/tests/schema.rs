//! Run the chain-dependent schema assertions with the same index settings
//! as the command line. Protocol-only calls have no chain configuration.
use super::*;
use fluxd_chainstate::state::ChainStateOptions;

fn profiles() -> impl Iterator<Item = ChainStateOptions> {
    ["", "--lite", "--fluxnode", "--explorer"]
        .into_iter()
        .map(|flag| {
            let dir = tempfile::tempdir().unwrap();
            let mut args = vec![
                "start",
                "--regtest",
                "--data-dir",
                dir.path().to_str().unwrap(),
            ];
            if !flag.is_empty() {
                args.push(flag);
            }
            let crate::CliAction::Run(config) =
                crate::parse_args_from(args.into_iter().map(String::from), false).unwrap()
            else {
                panic!("unexpected startup action");
            };
            crate::chainstate_options_for(&config)
        })
}

fn indexed_result(
    options: ChainStateOptions,
    index: SecondaryIndex,
    result: Result<Value, RpcError>,
) -> Option<Value> {
    if index.enabled(options) {
        return Some(result.expect("enabled index should serve the active tip"));
    }
    let err = result.expect_err("disabled index must not serve partial history");
    assert_eq!(err.code, RPC_MISC_ERROR);
    assert!(
        err.message
            .contains(&format!("{} unavailable at the active tip", index.name())),
        "{}",
        err.message
    );
    None
}

#[test]
fn getblockchaininfo_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, data_dir) = regtest_chain_with_options(options);
        let value =
            rpc_getblockchaininfo(&chainstate, Vec::new(), &params, &data_dir).expect("rpc");
        let obj = value.as_object().expect("object");

        let chain = obj.get("chain").and_then(Value::as_str).unwrap_or("");
        assert_eq!(chain, "regtest");

        for key in [
            "blocks",
            "headers",
            "bestblockhash",
            "difficulty",
            "verificationprogress",
            "chainwork",
            "pruned",
            "size_on_disk",
            "commitments",
            "softforks",
            "valuePools",
            "upgrades",
            "consensus",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }

        assert!(obj.get("bestblockhash").and_then(Value::as_str).is_some());
        let best_block = obj.get("bestblockhash").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(best_block));
        assert!(obj.get("softforks").and_then(Value::as_array).is_some());
        assert!(obj.get("commitments").and_then(Value::as_u64).is_some());
    }
}

#[test]
fn gettxoutsetinfo_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, _params, data_dir) = regtest_chain_with_options(options);
        let value = rpc_gettxoutsetinfo(&chainstate, Vec::new(), &data_dir).expect("rpc");
        let obj = value.as_object().expect("object");

        for key in [
            "height",
            "bestblock",
            "transactions",
            "txouts",
            "bytes_serialized",
            "hash_serialized",
            "total_amount",
            "total_amount_zat",
            "utxo_commitment_v1",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }

        assert!(obj.get("bestblock").and_then(Value::as_str).is_some());
        let best_block = obj.get("bestblock").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(best_block));

        let hash_serialized = obj.get("hash_serialized").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(hash_serialized));

        let info = chainstate.utxo_set_info().expect("snapshot");
        assert_eq!(
            obj["utxo_commitment_v1"],
            hex_bytes(&info.utxo_commitment_v1)
        );
        assert_eq!(obj["total_amount_zat"], info.total_amount);
        assert_eq!(obj["sprout_pool_zat"], info.value_pools.sprout);
        assert_eq!(obj["sapling_pool_zat"], info.value_pools.sapling);
        assert_eq!(obj["bestblock"], hash256_to_hex(&info.best_block));
        assert_eq!(obj["height"], info.height);
    }
}

#[test]
fn getinfo_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, data_dir) = regtest_chain_with_options(options);
        let mempool = Mutex::new(Mempool::new(0));
        let wallet =
            Mutex::new(Wallet::load_or_create(&data_dir, params.network).expect("create wallet"));
        let net_totals = NetTotals::default();
        let peer_registry = PeerRegistry::default();
        let mempool_policy = MempoolPolicy::standard(0, false);

        let value = rpc_getinfo(
            &chainstate,
            &mempool,
            &wallet,
            Vec::new(),
            &params,
            &data_dir,
            &net_totals,
            &peer_registry,
            &mempool_policy,
        )
        .expect("rpc");
        let obj = value.as_object().expect("object");

        for key in [
            "version",
            "protocolversion",
            "walletversion",
            "balance",
            "blocks",
            "timeoffset",
            "connections",
            "proxy",
            "difficulty",
            "testnet",
            "keypoololdest",
            "keypoolsize",
            "paytxfee",
            "relayfee",
            "errors",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }

        assert!(obj.get("version").and_then(Value::as_i64).is_some());
        assert!(obj.get("protocolversion").and_then(Value::as_i64).is_some());
        assert!(obj.get("walletversion").and_then(Value::as_i64).is_some());
        assert!(obj.get("balance").and_then(Value::as_f64).is_some());
        assert!(obj.get("blocks").and_then(Value::as_i64).is_some());
        assert!(obj.get("connections").and_then(Value::as_i64).is_some());
    }
}

#[test]
fn getdbinfo_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, _params, data_dir, store) = regtest_store_with_options(options);
        let value = rpc_getdbinfo(&chainstate, store.as_ref(), Vec::new(), &data_dir).expect("rpc");
        let obj = value.as_object().expect("object");
        for key in [
            "backend",
            "paths",
            "chain",
            "supply",
            "sizes",
            "flatfiles_meta",
            "flatfiles_fs",
            "db_partitions",
            "files",
            "fjall",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn getchaintips_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, _params, _data_dir) = regtest_chain_with_options(options);
        let value = rpc_getchaintips(&chainstate, Vec::new()).expect("rpc");
        let tips = value.as_array().expect("array");
        assert!(!tips.is_empty());
        let tip = tips[0].as_object().expect("object");
        for key in ["height", "hash", "branchlen", "status"] {
            assert!(tip.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn getblockheader_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir) = regtest_chain_with_options(options);
        let best = chainstate
            .best_block()
            .expect("best block")
            .expect("best block present");
        let hash_hex = hash256_to_hex(&best.hash);
        let value = rpc_getblockheader(&chainstate, vec![Value::String(hash_hex.clone())], &params)
            .expect("rpc");
        let obj = value.as_object().expect("object");
        for key in [
            "hash",
            "confirmations",
            "height",
            "version",
            "merkleroot",
            "finalsaplingroot",
            "time",
            "bits",
            "difficulty",
            "chainwork",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        assert_eq!(obj.get("hash").and_then(Value::as_str).unwrap(), hash_hex);
    }
}

#[test]
fn getblock_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir) = regtest_chain_with_options(options);
        let best = chainstate
            .best_block()
            .expect("best block")
            .expect("best block present");
        let value = rpc_getblock(&chainstate, vec![json!(best.height)], &params).expect("rpc");
        let obj = value.as_object().expect("object");
        for key in [
            "hash",
            "confirmations",
            "size",
            "height",
            "version",
            "merkleroot",
            "finalsaplingroot",
            "tx",
            "time",
            "bits",
            "difficulty",
            "chainwork",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        assert!(obj.get("tx").and_then(Value::as_array).is_some());
    }
}

#[test]
fn gettxout_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir, _address, txid, vout) =
            funded_regtest_chain_with_options(options);
        let mempool = Mutex::new(Mempool::new(0));
        let value = rpc_gettxout(
            &chainstate,
            &mempool,
            vec![Value::String(hash256_to_hex(&txid)), json!(vout)],
            &params,
        )
        .expect("rpc");
        let obj = value.as_object().expect("object");
        for key in [
            "bestblock",
            "confirmations",
            "value",
            "scriptPubKey",
            "version",
            "coinbase",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        let bestblock = obj.get("bestblock").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(bestblock));
    }
}

#[test]
fn getspentinfo_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, _params, _data_dir, _address, txid, vout) =
            funded_regtest_chain_with_options(options);

        let outpoint = OutPoint {
            hash: txid,
            index: vout,
        };
        let key = fluxd_chainstate::utxo::outpoint_key_bytes(&outpoint);
        let spent = fluxd_chainstate::spentindex::SpentIndexValue {
            txid: [0x44u8; 32],
            input_index: 7,
            block_height: 123,
            details: None,
        };
        let mut batch = WriteBatch::new();
        batch.put(Column::SpentIndex, key.as_bytes(), spent.encode());
        chainstate.commit_batch(batch).expect("insert spent index");

        let Some(object_form) = indexed_result(
            options,
            SecondaryIndex::Spent,
            rpc_getspentinfo(
                &chainstate,
                vec![json!({"txid": hash256_to_hex(&txid), "index": vout })],
            ),
        ) else {
            continue;
        };
        let obj = object_form.as_object().expect("object");
        for key in ["txid", "index", "height"] {
            assert!(obj.contains_key(key), "missing key {key}");
        }

        let positional = rpc_getspentinfo(
            &chainstate,
            vec![Value::String(hash256_to_hex(&txid)), json!(vout)],
        )
        .expect("rpc");
        assert_eq!(positional, object_form);

        let not_found =
            rpc_getspentinfo(&chainstate, vec![Value::String("00".repeat(32)), json!(0)])
                .unwrap_err();
        assert_eq!(not_found.code, RPC_INVALID_ADDRESS_OR_KEY);
    }
}

#[test]
fn getaddressutxos_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir, address, _txid, _vout) =
            funded_regtest_chain_with_options(options);
        let Some(value) = indexed_result(
            options,
            SecondaryIndex::Address,
            rpc_getaddressutxos(&chainstate, vec![Value::String(address.clone())], &params),
        ) else {
            continue;
        };
        let utxos = value.as_array().expect("array");
        assert!(!utxos.is_empty());
        let first = utxos[0].as_object().expect("object");
        for key in [
            "address",
            "txid",
            "outputIndex",
            "script",
            "satoshis",
            "height",
        ] {
            assert!(first.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn getaddressutxos_chaininfo_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir, address, _txid, _vout) =
            funded_regtest_chain_with_options(options);
        let Some(value) = indexed_result(
            options,
            SecondaryIndex::Address,
            rpc_getaddressutxos(
                &chainstate,
                vec![json!({"addresses": [address], "chainInfo": true })],
                &params,
            ),
        ) else {
            continue;
        };
        let obj = value.as_object().expect("object");
        for key in ["utxos", "hash", "height"] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn getaddressbalance_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir, address, _txid, _vout) =
            funded_regtest_chain_with_options(options);
        let Some(value) = indexed_result(
            options,
            SecondaryIndex::Address,
            rpc_getaddressbalance(&chainstate, vec![Value::String(address)], &params),
        ) else {
            continue;
        };
        let obj = value.as_object().expect("object");
        for key in ["balance", "received"] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn getaddressdeltas_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir, address, _txid, _vout) =
            funded_regtest_chain_with_options(options);
        let Some(value) = indexed_result(
            options,
            SecondaryIndex::Address,
            rpc_getaddressdeltas(&chainstate, vec![Value::String(address)], &params),
        ) else {
            continue;
        };
        let deltas = value.as_array().expect("array");
        assert!(!deltas.is_empty());
        let first = deltas[0].as_object().expect("object");
        for key in [
            "address",
            "blockindex",
            "height",
            "index",
            "satoshis",
            "txid",
        ] {
            assert!(first.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn getblocksubsidy_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir) = regtest_chain_with_options(options);
        let value = rpc_getblocksubsidy(&chainstate, Vec::new(), &params).expect("rpc");
        let obj = value.as_object().expect("object");
        assert!(obj.contains_key("miner"));
    }
}

#[test]
fn getblockdeltas_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir, _address, _txid, _vout) =
            funded_regtest_chain_with_options(options);
        let value = rpc_getblockdeltas(&chainstate, vec![json!(1)], &params).expect("rpc");
        let obj = value.as_object().expect("object");
        for key in [
            "hash",
            "confirmations",
            "size",
            "height",
            "version",
            "merkleroot",
            "deltas",
            "time",
            "mediantime",
            "nonce",
            "bits",
            "difficulty",
            "chainwork",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        assert!(obj.get("deltas").and_then(Value::as_array).is_some());
    }
}

#[test]
fn getmininginfo_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir) = regtest_chain_with_options(options);
        let mempool = Mutex::new(Mempool::new(0));
        let header_metrics = HeaderMetrics::default();
        let value = rpc_getmininginfo(&chainstate, &mempool, Vec::new(), &params, &header_metrics)
            .expect("rpc");
        let obj = value.as_object().expect("object");
        for key in [
            "blocks",
            "currentblocksize",
            "currentblocktx",
            "difficulty",
            "errors",
            "generate",
            "genproclimit",
            "localsolps",
            "networksolps",
            "networkhashps",
            "pooledtx",
            "testnet",
            "chain",
            "ponminter",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn decodescript_has_cpp_schema_keys() {
    for options in profiles() {
        let (_chainstate, params, _data_dir) = regtest_chain_with_options(options);
        let script = p2pkh_script([0x55u8; 20]);
        let hex = hex_bytes(&script);
        let value = rpc_decodescript(vec![Value::String(hex)], &params).expect("rpc");
        let obj = value.as_object().expect("object");
        for key in ["asm", "hex", "type", "p2sh"] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn createmultisig_has_cpp_schema_keys() {
    for options in profiles() {
        let (_chainstate, params, data_dir) = regtest_chain_with_options(options);
        let wallet = Mutex::new(Wallet::load_or_create(&data_dir, params.network).expect("wallet"));
        let secret_a = SecretKey::from_slice(&[2u8; 32]).expect("secret key");
        let secret_b = SecretKey::from_slice(&[3u8; 32]).expect("secret key");
        let pub_a = secret_key_pubkey_bytes(&secret_a, true);
        let pub_b = secret_key_pubkey_bytes(&secret_b, true);

        let value = rpc_createmultisig(
            &wallet,
            vec![
                json!(1),
                Value::Array(vec![
                    Value::String(hex_bytes(&pub_a)),
                    Value::String(hex_bytes(&pub_b)),
                ]),
            ],
            &params,
        )
        .expect("rpc");
        let obj = value.as_object().expect("object");
        for key in ["address", "redeemScript"] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn listfluxnodeconf_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, data_dir) = regtest_chain_with_options(options);

        let collateral_hash = [0x42u8; 32];
        let txhash_hex = hash256_to_hex(&collateral_hash);
        std::fs::write(
            data_dir.join("fluxnode.conf"),
            format!("fn1 127.0.0.1:16125 operatorkey {txhash_hex} 0\n"),
        )
        .expect("write fluxnode.conf");

        let value = rpc_listfluxnodeconf(&chainstate, Vec::new(), &params, &data_dir).expect("rpc");
        let list = value.as_array().expect("array");
        assert_eq!(list.len(), 1);

        let obj = list[0].as_object().expect("object");
        for key in [
            "alias",
            "status",
            "collateral",
            "txHash",
            "outputIndex",
            "privateKey",
            "address",
            "ip",
            "network",
            "added_height",
            "confirmed_height",
            "last_confirmed_height",
            "last_paid_height",
            "tier",
            "payment_address",
            "activesince",
            "lastpaid",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }

        let txhash = obj.get("txHash").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(txhash));
    }
}

#[test]
fn getfluxnodeoutputs_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, data_dir) = regtest_chain_with_options(options);

        let collateral = OutPoint {
            hash: [0x43u8; 32],
            index: 0,
        };
        let txhash_hex = hash256_to_hex(&collateral.hash);
        std::fs::write(
            data_dir.join("fluxnode.conf"),
            format!("fn1 127.0.0.1:16125 operatorkey {txhash_hex} 0\n"),
        )
        .expect("write fluxnode.conf");

        let utxo = fluxd_chainstate::utxo::UtxoEntry {
            value: 1_000 * COIN,
            script_pubkey: vec![0x51],
            height: 0,
            tx_version: None,
            is_coinbase: false,
        };
        let key = fluxd_chainstate::utxo::outpoint_key_bytes(&collateral);
        let mut batch = WriteBatch::new();
        batch.put(Column::Utxo, key.as_bytes(), utxo.encode());
        chainstate.commit_batch(batch).expect("commit utxo");

        let value =
            rpc_getfluxnodeoutputs(&chainstate, Vec::new(), &params, &data_dir).expect("rpc");
        let list = value.as_array().expect("array");
        assert_eq!(list.len(), 1);
        let obj = list[0].as_object().expect("object");
        for key in ["txhash", "outputidx", "Flux Amount", "Confirmations"] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        let txhash = obj.get("txhash").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(txhash));
    }
}

#[test]
fn startfluxnode_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, data_dir) = regtest_chain_with_options(options);
        let txhash_hex = hash256_to_hex(&[0x44u8; 32]);
        std::fs::write(
            data_dir.join("fluxnode.conf"),
            format!("fn1 127.0.0.1:16125 operatorkey {txhash_hex} 0\n"),
        )
        .expect("write fluxnode.conf");

        let wallet = Mutex::new(Wallet::load_or_create(&data_dir, params.network).expect("wallet"));
        let mempool = Mutex::new(Mempool::new(0));
        let mempool_policy = MempoolPolicy::standard(0, false);
        let mempool_metrics = MempoolMetrics::default();
        let fee_estimator = Mutex::new(FeeEstimator::new(128));
        let mempool_flags = ValidationFlags::default();
        let (tx_announce, _rx) = broadcast::channel(16);

        let value = rpc_startfluxnode(
            &chainstate,
            &wallet,
            &mempool,
            &mempool_policy,
            &mempool_metrics,
            &fee_estimator,
            &mempool_flags,
            vec![json!("all"), json!(false)],
            &params,
            &tx_announce,
            &data_dir,
        )
        .expect("rpc");

        let obj = value.as_object().expect("object");
        assert!(obj.contains_key("overall"));
        let detail = obj
            .get("detail")
            .and_then(Value::as_array)
            .expect("detail array");
        assert_eq!(detail.len(), 1);
        let entry = detail[0].as_object().expect("detail entry");
        for key in [
            "alias",
            "outpoint",
            "result",
            "transaction_built",
            "transaction_signed",
            "transaction_commited",
            "errorMessage",
        ] {
            assert!(entry.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn startdeterministicfluxnode_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, data_dir) = regtest_chain_with_options(options);

        let wallet = Mutex::new(Wallet::load_or_create(&data_dir, params.network).expect("wallet"));
        let mempool = Mutex::new(Mempool::new(0));
        let mempool_policy = MempoolPolicy::standard(0, false);
        let mempool_metrics = MempoolMetrics::default();
        let fee_estimator = Mutex::new(FeeEstimator::new(128));
        let mempool_flags = ValidationFlags::default();
        let (tx_announce, _rx) = broadcast::channel(16);

        let value = rpc_startdeterministicfluxnode(
            &chainstate,
            &wallet,
            &mempool,
            &mempool_policy,
            &mempool_metrics,
            &fee_estimator,
            &mempool_flags,
            vec![json!("missing-alias"), json!(false)],
            &params,
            &tx_announce,
            &data_dir,
        )
        .expect("rpc");

        let obj = value.as_object().expect("object");
        assert!(obj.contains_key("overall"));
        let detail = obj
            .get("detail")
            .and_then(Value::as_array)
            .expect("detail array");
        assert_eq!(detail.len(), 1);
        let entry = detail[0].as_object().expect("detail entry");
        for key in [
            "alias",
            "outpoint",
            "transaction_built",
            "transaction_signed",
            "transaction_commited",
            "result",
            "errorMessage",
            "error",
        ] {
            assert!(entry.contains_key(key), "missing key {key}");
        }
    }
}

#[test]
fn getblocktemplate_has_cpp_schema_keys() {
    for options in profiles() {
        let (chainstate, params, _data_dir) = regtest_chain_with_options(options);
        let mempool = Mutex::new(Mempool::new(0));
        let mempool_policy = MempoolPolicy::standard(0, true);
        let flags = ValidationFlags::default();

        let pubkey_hash = [0x11u8; 20];
        let script_pubkey = p2pkh_script(pubkey_hash);
        let miner_address =
            script_pubkey_to_address(&script_pubkey, params.network).expect("p2pkh address");

        let value = rpc_getblocktemplate(
            &chainstate,
            &mempool,
            &mempool_policy,
            Vec::new(),
            &params,
            &flags,
            Some(&miner_address),
        )
        .expect("rpc");
        let obj = value.as_object().expect("object");

        for key in [
            "capabilities",
            "version",
            "previousblockhash",
            "finalsaplingroothash",
            "transactions",
            "coinbasetxn",
            "longpollid",
            "target",
            "mintime",
            "mutable",
            "noncerange",
            "sigoplimit",
            "sizelimit",
            "curtime",
            "bits",
            "height",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }

        let prev_hash = obj
            .get("previousblockhash")
            .and_then(Value::as_str)
            .unwrap();
        assert!(is_hex_64(prev_hash));
        let sapling_root = obj
            .get("finalsaplingroothash")
            .and_then(Value::as_str)
            .unwrap();
        assert!(is_hex_64(sapling_root));
        let target = obj.get("target").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(target));

        let coinbase = obj.get("coinbasetxn").and_then(Value::as_object).unwrap();
        for key in ["data", "hash", "depends", "fee", "sigops", "required"] {
            assert!(coinbase.contains_key(key), "missing coinbasetxn key {key}");
        }
        let coinbase_hash = coinbase.get("hash").and_then(Value::as_str).unwrap();
        assert!(is_hex_64(coinbase_hash));
        assert!(coinbase.get("depends").and_then(Value::as_array).is_some());
        assert!(coinbase.get("required").and_then(Value::as_bool).is_some());
    }
}

#[test]
fn gettxout_works_in_all_modes_and_with_pruned_v1_coins() {
    use fluxd_chainstate::utxo::outpoint_key_bytes;

    for options in profiles() {
        let (chain, params, _data, _address, txid, index) =
            funded_regtest_chain_with_options(options);
        let pool = Mutex::new(Mempool::new(0));
        let query = |hash, vout| {
            rpc_gettxout(
                &chain,
                &pool,
                vec![json!(hash256_to_hex(&hash)), vout, json!(false)],
                &params,
            )
        };
        let outpoint = OutPoint { hash: txid, index };
        let mut entry = chain.utxo_entry(&outpoint).unwrap().unwrap();
        assert_eq!(entry.tx_version, Some(1), "{options:?}");
        let result = query(txid, json!(index)).unwrap();
        assert_eq!(result["version"], 1);
        assert_eq!(result["confirmations"], 1);
        assert_eq!(result["coinbase"], true);
        assert!(query(txid, json!(1u64 << 32)).is_err());
        assert!(query(txid, json!(-1)).is_err());
        assert_eq!(
            query(fluxd_chainstate::state::GENESIS_COINBASE_TXID, json!(0)).unwrap(),
            Value::Null
        );
        // A legacy coin can recover its version from an available block,
        // independently of the optional transaction index.
        let key = outpoint_key_bytes(&outpoint);
        let mut batch = WriteBatch::new();
        entry.tx_version = None;
        batch.put(Column::Utxo, key.as_bytes(), entry.encode());
        chain.commit_batch(batch).unwrap();
        assert_eq!(query(txid, json!(index)).unwrap(), result);
        let hash = chain.best_block().unwrap().unwrap().hash;
        let mut batch = WriteBatch::new();
        batch.delete(Column::BlockIndex, hash);
        chain.commit_batch(batch).unwrap();
        let legacy = query(txid, json!(index)).unwrap();
        assert_eq!(legacy["version"], Value::Null);
        assert_eq!(legacy["value"], result["value"]);
        entry.tx_version = Some(1);
        let mut batch = WriteBatch::new();
        batch.put(Column::Utxo, key.as_bytes(), entry.encode());
        chain.commit_batch(batch).unwrap();
        assert_eq!(query(txid, json!(index)).unwrap(), result);
    }
}
