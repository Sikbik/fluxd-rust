use super::*;
use crate::tests::{build_coinbase_tx, connect_regtest_block};
use fluxd_chainstate::flatfiles::FlatFileStore;
use fluxd_chainstate::index_readiness::IndexCoverage;
use fluxd_chainstate::state::ChainStateOptions;
use fluxd_storage::memory::MemoryStore;
use fluxd_storage::Column;

struct Fixture {
    chain: ChainState<MemoryStore>,
    params: ChainParams,
    wallet: Mutex<Wallet>,
    mp: Mutex<Mempool>,
    dest: String,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(options: ChainStateOptions) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let blocks = dir.path().join("blocks");
        let chain = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(&blocks, 10_000_000).unwrap(),
            FlatFileStore::new_with_prefix(&blocks, "undo", 10_000_000).unwrap(),
            128,
            options,
        );
        chain.set_flatfile_sync_on_append(false);
        let mut params = fluxd_consensus::params::chain_params(Network::Regtest);
        crate::ensure_genesis(
            &chain,
            &params,
            &ValidationFlags::default(),
            None,
            &Mutex::new(()),
        )
        .unwrap();
        for (idx, upgrade) in params.consensus.upgrades.iter_mut().enumerate() {
            if idx != UpgradeIndex::Pon.as_usize() {
                upgrade.activation_height = 0;
            }
        }
        params.consensus.coinbase_must_be_protected = false;
        let mut wallet = Wallet::load_or_create(dir.path(), params.network).unwrap();
        let dest = wallet.generate_new_address(true).unwrap();
        Self {
            chain,
            params,
            wallet: Mutex::new(wallet),
            mp: Mutex::new(Mempool::new(1_000_000)),
            dest,
            dir,
        }
    }

    fn height(&self) -> i32 {
        self.chain.best_block().unwrap().unwrap().height
    }

    fn mine(&self, pay: Vec<u8>, txs: Vec<Transaction>) -> Hash256 {
        let h = self.height() + 1;
        let mut transactions = vec![build_coinbase_tx(h, &self.params, pay)];
        transactions.extend(txs);
        connect_regtest_block(&self.chain, &self.params, h, transactions)
    }

    fn advance(&self, blocks: i32) {
        for _ in 0..blocks {
            self.mine(vec![], vec![]);
        }
    }

    fn disconnect(&self, hash: Hash256) {
        let batch = self.chain.disconnect_block(&hash).unwrap();
        self.chain.commit_batch(batch).unwrap();
    }

    fn fund(&self, vault: &Value) {
        self.mine(
            bytes_from_hex(vault["scriptPubKey"].as_str().unwrap()).unwrap(),
            vec![],
        );
        self.advance(COINBASE_MATURITY - 1);
    }

    fn hash_vault(&self, multisig: bool) -> Value {
        let vault = if multisig {
            rpc_createpqmultisigvault(&self.wallet, vec![], &self.params)
        } else {
            rpc_createpqvault(&self.wallet, vec![], &self.params)
        }
        .unwrap();
        self.fund(&vault);
        vault
    }

    fn sweep(&self, fee: i64) -> Transaction {
        let store = PqVaultStore::load(self.dir.path()).unwrap().unwrap();
        let outcome = sweep_pq_vault_record(
            &self.chain,
            &self.mp,
            &MempoolPolicy::standard(1000, true),
            &MempoolMetrics::default(),
            &Mutex::new(FeeEstimator::new(1000)),
            &ValidationFlags {
                check_script: true,
                ..Default::default()
            },
            &self.wallet,
            &store.vaults[0],
            &self.dest,
            None,
            fee,
            &self.params,
            &broadcast::channel(8).0,
        )
        .unwrap();
        let id = hash256_from_hex(&outcome.txid).unwrap();
        self.mp.lock().unwrap().remove(&id).unwrap().tx
    }

    fn hash_row(&self) -> Value {
        rpc_listpqvaults(
            &self.chain,
            &self.mp,
            &self.wallet,
            vec![json!(true)],
            &self.params,
        )
        .unwrap()["vaults"][0]
            .clone()
    }

    fn timelock_row(&self) -> Value {
        rpc_listpqtimelockvaults(&self.chain, &self.mp, &self.wallet, vec![], &self.params).unwrap()
            ["vaults"][0]
            .clone()
    }

    fn clawback(&self) -> Value {
        let vault = rpc_createpqclawbackvault(
            &self.chain,
            &self.wallet,
            vec![
                json!(1),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                json!(true),
            ],
            &self.params,
        )
        .unwrap();
        self.fund(&vault);
        vault
    }

    fn submit(&self, tx: &Transaction) {
        submit_raw_transaction(
            &self.chain,
            &self.mp,
            &MempoolPolicy::standard(1000, true),
            &MempoolMetrics::default(),
            &Mutex::new(FeeEstimator::new(1000)),
            &ValidationFlags {
                check_script: true,
                ..Default::default()
            },
            &self.params,
            &broadcast::channel(8).0,
            true,
            false,
            tx.consensus_encode().unwrap(),
        )
        .unwrap();
    }

    fn spend_timelock(&self, args: Vec<Value>, wallet: &Mutex<Wallet>) -> Transaction {
        let result = rpc_spendpqtimelockvault(
            &self.chain,
            &self.mp,
            &MempoolPolicy::standard(1000, true),
            &MempoolMetrics::default(),
            &Mutex::new(FeeEstimator::new(1000)),
            &ValidationFlags {
                check_script: true,
                ..Default::default()
            },
            wallet,
            args,
            &self.params,
            &broadcast::channel(8).0,
        )
        .unwrap();
        let id = hash256_from_hex(result["txid"].as_str().unwrap()).unwrap();
        self.mp.lock().unwrap().remove(&id).unwrap().tx
    }
}

fn assert_unconfirmed(row: &Value) {
    assert_eq!(row["archived"], false);
    assert!(row["spentTxid"].is_null());
    assert!(row["spentBranch"].is_null());
    assert!(row["spentHeight"].is_null());
    assert!(row["spentBlockHash"].is_null());
    assert_eq!(row["preimageExposed"], true);
}

fn assert_confirmed(row: &Value, txid: Hash256, height: i32, block: Hash256) {
    assert_eq!(row["archived"], true);
    assert!(row["pendingSpendTxid"].is_null());
    assert!(row["pendingSpendBranch"].is_null());
    assert_eq!(row["spentTxid"], hash256_to_hex(&txid));
    assert_eq!(row["spentHeight"], height);
    assert_eq!(row["spentBlockHash"], hash256_to_hex(&block));
    assert_eq!(row["preimageExposed"], true);
}

#[test]
fn hash_conflict_disconnect_replacement_and_refunding_without_indexes() {
    let f = Fixture::new(ChainStateOptions::standard());
    let vault = f.hash_vault(false);
    let a = f.sweep(10_000);
    let b = f.sweep(20_000);
    let aid = a.txid().unwrap();
    let bid = b.txid().unwrap();
    assert_ne!(aid, bid);
    let block = f.mine(vec![], vec![a]);
    assert_confirmed(&f.hash_row(), aid, f.height(), block);
    assert!(
        !reconcile_pq_vault_pending_spends(&f.chain, &f.mp, &f.wallet, f.params.network).unwrap()
    );
    let mut store = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    store.vaults[0].archived = false;
    store.save(f.dir.path()).unwrap();
    // The TUI's inventory toggle is a separate stored flag. The list RPC
    // groups all confirmed spends in its archived view.
    assert_confirmed(&f.hash_row(), aid, f.height(), block);
    let stored = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert!(!stored.vaults[0].archived);
    f.disconnect(block);
    let status = rpc_sspstatus(&f.chain, &f.mp, &f.wallet, vec![], &f.params).unwrap();
    assert_eq!(status["pqArchivedCount"], 0);
    assert_eq!(status["pqVaults"][0]["archived"], false);
    assert_unconfirmed(&f.hash_row());
    assert!(rotate_pq_seed_guarded(&f.chain, &f.mp, &f.wallet, f.params.network, false).is_err());
    let block = f.mine(vec![], vec![b]);
    assert_confirmed(&f.hash_row(), bid, f.height(), block);
    // Even an immature fresh deposit prevents automatic archival.
    let deposit = f.mine(
        bytes_from_hex(vault["scriptPubKey"].as_str().unwrap()).unwrap(),
        vec![],
    );
    assert_unconfirmed(&f.hash_row());
    f.disconnect(deposit);
    assert_confirmed(&f.hash_row(), bid, f.height(), block);
}

#[test]
fn timelock_replacement_uses_mined_branch_and_reorg_keeps_both_disclosures() {
    let f = Fixture::new(ChainStateOptions::full());
    let vault = f.clawback();
    let address = &vault["address"];
    let hot = f.spend_timelock(vec![json!(address), json!("hot"), json!(f.dest)], &f.wallet);
    let hot_id = hot.txid().unwrap();
    let kit = &vault["emergencyRecoveryKit"];
    let cold_dir = tempfile::tempdir().unwrap();
    let cold = Mutex::new(Wallet::load_or_create(cold_dir.path(), f.params.network).unwrap());
    let emergency = f.spend_timelock(
        vec![
            json!(address),
            json!("emergency"),
            json!(f.dest),
            json!(20_000),
            kit["emergency_privkey_wif"].clone(),
            kit["emergency_preimage_hex"].clone(),
            kit["redeem_script_hex"].clone(),
        ],
        &cold,
    );
    let cold_id = emergency.txid().unwrap();
    let block = f.mine(vec![], vec![emergency]);
    let row = f.timelock_row();
    assert_confirmed(&row, cold_id, f.height(), block);
    assert_eq!(row["spentBranch"], "emergency");
    assert_eq!(row["exposedBranches"], json!(["hot", "emergency"]));
    f.disconnect(block);
    // The mempool may already have recovered a different valid branch.
    f.submit(&hot);
    let row = f.timelock_row();
    assert_unconfirmed(&row);
    assert_eq!(row["pendingSpendTxid"], hash256_to_hex(&hot_id));
    assert_eq!(row["pendingSpendBranch"], "hot");
    assert_eq!(row["exposedBranches"], json!(["hot", "emergency"]));
    f.mp.lock().unwrap().remove(&hot_id);
    let row = f.timelock_row();
    assert_unconfirmed(&row);
    assert!(row["pendingSpendTxid"].is_null());
    assert!(row["pendingSpendBranch"].is_null());
    f.advance(1);
    let replacement = f.mine(vec![], vec![hot]);
    let row = f.timelock_row();
    assert_confirmed(&row, hot_id, f.height(), replacement);
    assert_eq!(row["spentBranch"], "hot");
    assert_eq!(row["exposedBranches"], json!(["hot", "emergency"]));
}

#[test]
fn multisig_needs_active_body_and_prevout_evidence_even_with_indexes() {
    let f = Fixture::new(ChainStateOptions::full());
    f.hash_vault(true);
    let tx = f.sweep(10_000);
    let id = tx.txid().unwrap();
    let block = f.mine(vec![], vec![tx]);
    let h = f.height();
    let entry = f.chain.block_index_entry(&block).unwrap().unwrap();
    let store = f.chain.store();
    // Pruned body, then a retained but unrelated body. Even txindex and
    // spentindex together are insufficient proof of a specific opening.
    store.delete(Column::BlockIndex, &block).unwrap();
    assert_unconfirmed(&f.hash_row());
    let other = f.chain.height_hash(h - 1).unwrap().unwrap();
    let wrong = f.chain.block_index_entry(&other).unwrap().unwrap();
    store
        .put(Column::BlockIndex, &block, &wrong.encode())
        .unwrap();
    assert_unconfirmed(&f.hash_row());
    store
        .put(Column::BlockIndex, &block, &entry.encode())
        .unwrap();
    store.delete(Column::BlockUndo, &block).unwrap();
    assert_confirmed(&f.hash_row(), id, h, block);
    let tip = f.chain.best_block().unwrap().unwrap();
    IndexCoverage::invalidate(store, &tip, &[SecondaryIndex::Address]).unwrap();
    assert_confirmed(&f.hash_row(), id, h, block);
    IndexCoverage::invalidate(store, &tip, &[SecondaryIndex::Spent]).unwrap();
    assert_confirmed(&f.hash_row(), id, h, block);
    // No valid secondary coverage, no undo and no original funding body.
    let funding = f.chain.height_hash(1).unwrap().unwrap();
    store.delete(Column::BlockIndex, &funding).unwrap();
    assert_unconfirmed(&f.hash_row());
}

#[test]
fn legacy_txid_only_requires_exact_match_and_history_lookup_is_bounded() {
    for indexed in [false, true] {
        let f = Fixture::new(if indexed {
            ChainStateOptions::full()
        } else {
            ChainStateOptions::standard()
        });
        f.hash_vault(false);
        let tx = f.sweep(10_000);
        let id = tx.txid().unwrap();
        let mut legacy = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
        legacy.spends.clear();
        legacy.vaults[0].pending_spend_txid = None;
        legacy.vaults[0].spent_txid = Some("ff".repeat(32));
        legacy.vaults[0].archived = true;
        legacy.save(f.dir.path()).unwrap();
        assert!(serde_json::to_value(&legacy)
            .unwrap()
            .get("spends")
            .is_none());
        let block = f.mine(vec![], vec![tx]);
        let height = f.height();
        assert_unconfirmed(&f.hash_row());
        legacy.vaults[0].spent_txid = None;
        legacy.vaults[0].pending_spend_txid = Some(hash256_to_hex(&id));
        legacy.vaults[0].archived = false;
        legacy.save(f.dir.path()).unwrap();
        assert_confirmed(&f.hash_row(), id, height, block);
        f.advance(65);
        // A known active height still works outside the search window.
        assert_confirmed(&f.hash_row(), id, height, block);
        legacy.save(f.dir.path()).unwrap();
        if indexed {
            assert_confirmed(&f.hash_row(), id, height, block);
            // The original transaction and its funding output can still
            // be located with txindex alone, after undo has expired.
            let tip = f.chain.best_block().unwrap().unwrap();
            let store = f.chain.store();
            IndexCoverage::invalidate(
                store,
                &tip,
                &[SecondaryIndex::Address, SecondaryIndex::Spent],
            )
            .unwrap();
            legacy.save(f.dir.path()).unwrap();
            assert_confirmed(&f.hash_row(), id, height, block);
            IndexCoverage::invalidate(store, &tip, &[SecondaryIndex::Tx]).unwrap();
            legacy.save(f.dir.path()).unwrap();
            assert_unconfirmed(&f.hash_row());
        } else {
            assert_unconfirmed(&f.hash_row());
        }
    }
}

#[test]
fn partial_export_exposes_preimage_and_split_conflicts_do_not_prove_a_sweep() {
    let f = Fixture::new(ChainStateOptions::full());
    let vault = f.hash_vault(false);
    f.fund(&vault);
    let script = bytes_from_hex(vault["scriptPubKey"].as_str().unwrap()).unwrap();
    let coins = f.chain.scan_utxos_for_scripts(&[script]).unwrap();
    assert_eq!(coins.len(), 2);
    let mut splits = Vec::new();
    for (op, coin) in coins {
        let partial = rpc_spendpqvault(
            &f.chain,
            &f.mp,
            &MempoolPolicy::standard(1000, true),
            &MempoolMetrics::default(),
            &Mutex::new(FeeEstimator::new(1000)),
            &ValidationFlags::default(),
            &f.wallet,
            vec![
                json!(hash256_to_hex(&op.hash)),
                json!(op.index),
                json!(f.dest),
                amount_to_value(coin.value - 10_000),
                vault["preimage"].clone(),
                vault["redeemScript"].clone(),
                json!(0.0001),
                json!(false),
                json!(true),
            ],
            &f.params,
            &broadcast::channel(8).0,
        )
        .unwrap();
        let row = f.hash_row();
        assert_unconfirmed(&row);
        assert!(row["pendingSpendTxid"].is_null());
        splits.push(
            Transaction::consensus_decode(
                &bytes_from_hex(partial["hex"].as_str().unwrap()).unwrap(),
            )
            .unwrap(),
        );
    }
    let sweep = f.sweep(10_000);
    assert_eq!(sweep.vin.len(), 2);
    f.mine(vec![], splits);
    let row = f.hash_row();
    assert_unconfirmed(&row);
    assert!(row["pendingSpendTxid"].is_null());
    // With only a seed, a spending delta proves exposure but choosing
    // either of these two transactions as the full sweep would be wrong.
    let mut seed_only = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    seed_only.vaults.clear();
    seed_only.spends.clear();
    seed_only.save(f.dir.path()).unwrap();
    recover_pq_vaults_from_seed(&f.chain, &f.mp, &f.wallet, None, 2, 0, f.params.network).unwrap();
    assert_unconfirmed(&f.hash_row());
}

#[test]
fn recovery_does_not_archive_an_immature_deposit_or_a_mempool_spend() {
    let f = Fixture::new(ChainStateOptions::full());
    let vault = rpc_createpqvault(&f.wallet, vec![], &f.params).unwrap();
    f.mine(
        bytes_from_hex(vault["scriptPubKey"].as_str().unwrap()).unwrap(),
        vec![],
    );
    let recover = || {
        recover_pq_vaults_from_seed(&f.chain, &f.mp, &f.wallet, None, 2, 0, f.params.network)
            .unwrap();
    };
    recover();
    let row = f.hash_row();
    assert_eq!(row["archived"], false);
    assert_eq!(row["preimageExposed"], false);
    f.advance(COINBASE_MATURITY - 1);
    let tx = f.sweep(10_000);
    f.submit(&tx);
    recover();
    let row = f.hash_row();
    assert_unconfirmed(&row);
    assert_eq!(row["pendingSpendTxid"], hash256_to_hex(&tx.txid().unwrap()));
    assert!(rotate_pq_seed_guarded(&f.chain, &f.mp, &f.wallet, f.params.network, false).is_err());
    let id = tx.txid().unwrap();
    let block = f.mine(vec![], vec![tx]);
    let mut seed_only = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    seed_only.vaults.clear();
    seed_only.spends.clear();
    seed_only.save(f.dir.path()).unwrap();
    recover();
    let recovered = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert!(!recovered.vaults[0].archived);
    assert!(recovered.vaults[0].spent_txid.is_none());
    assert_confirmed(&f.hash_row(), id, f.height(), block);
}

#[test]
fn legacy_timelock_rechecks_branch_and_external_alarm_exposure_survives_eviction() {
    let f = Fixture::new(ChainStateOptions::lite());
    let vault = f.clawback();
    let mut legacy = PqTimelockVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert!(serde_json::to_value(&legacy)
        .unwrap()
        .get("spends")
        .is_none());
    let hot = f.spend_timelock(
        vec![vault["address"].clone(), json!("hot"), json!(f.dest)],
        &f.wallet,
    );
    let id = hot.txid().unwrap();

    // Restore a copy that never signed the transaction and observe it via alerts.
    legacy.save(f.dir.path()).unwrap();
    f.submit(&hot);
    let alarms = rpc_checkpqvaultalarms(&f.chain, &f.mp, &f.wallet, vec![]).unwrap();
    assert_eq!(alarms["alerts"][0]["confirmed"], false);
    f.mp.lock().unwrap().remove(&id);
    let row = f.timelock_row();
    assert_unconfirmed(&row);
    assert_eq!(row["exposedBranches"], json!(["hot"]));
    assert!(row["pendingSpendTxid"].is_null());

    // The historical pending branch is wrong. Inspect the mined script.
    legacy.vaults[0].pending_spend_txid = Some(hash256_to_hex(&id));
    legacy.vaults[0].pending_spend_branch = Some(Branch::Emergency);
    legacy.save(f.dir.path()).unwrap();
    f.submit(&hot);
    let block = f.mine(vec![], vec![hot]);
    let alarms = rpc_checkpqvaultalarms(&f.chain, &f.mp, &f.wallet, vec![]).unwrap();
    assert_eq!(alarms["alertCount"], 1);
    assert_eq!(alarms["alerts"][0]["confirmed"], true);
    assert_eq!(alarms["alerts"][0]["branch"], "hot_delayed");
    let row = f.timelock_row();
    assert_confirmed(&row, id, f.height(), block);
    assert_eq!(row["spentBranch"], "hot");
    f.chain.store().delete(Column::BlockIndex, &block).unwrap();
    assert_unconfirmed(&f.timelock_row());
}
