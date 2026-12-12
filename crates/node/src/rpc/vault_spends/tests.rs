use super::*;
use crate::rpc::tests::legacy_vaults::{
    incoming_deposit_script, legacy_hash_vault, recover_different_seed,
};
use crate::ssp::PqVaultRecord;
use crate::tests::{build_coinbase_tx, connect_regtest_block};
use fluxd_chainstate::flatfiles::FlatFileStore;
use fluxd_chainstate::index_readiness::IndexCoverage;
use fluxd_chainstate::state::ChainStateOptions;
use fluxd_storage::memory::MemoryStore;
use fluxd_storage::Column;

fn hash_script(vault: &PqVaultRecord) -> Vec<u8> {
    crate::pq_vault::pq_vault_script_pubkey(&bytes_from_hex(&vault.redeem_script_hex).unwrap())
}

pub(super) struct Fixture {
    pub(super) chain: ChainState<MemoryStore>,
    params: ChainParams,
    wallet: Mutex<Wallet>,
    mp: Mutex<Mempool>,
    dest: String,
    dir: tempfile::TempDir,
}

impl Fixture {
    pub(super) fn new(options: ChainStateOptions) -> Self {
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

    fn fund(&self, script: Vec<u8>) {
        self.mine(script, vec![]);
        self.advance(COINBASE_MATURITY - 1);
    }

    fn hash_vault(&self, multisig: bool) -> PqVaultRecord {
        let vault = legacy_hash_vault(&self.wallet, self.params.network, multisig);
        self.fund(hash_script(&vault));
        vault
    }

    fn sweep(&self, fee: i64) -> Transaction {
        let store = PqVaultStore::load(self.dir.path()).unwrap().unwrap();
        self.sweep_record(&store.vaults[0], fee)
    }

    fn sweep_record(&self, record: &PqVaultRecord, fee: i64) -> Transaction {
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
            record,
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
        self.fund(bytes_from_hex(vault["scriptPubKey"].as_str().unwrap()).unwrap());
        vault
    }

    // Restore the sidecar from before signing to model an external signer.
    fn external_opening(&self) -> Transaction {
        let vault = self.clawback();
        let original = PqTimelockVaultStore::load(self.dir.path())
            .unwrap()
            .unwrap();
        let hot = self.spend_timelock(
            vec![vault["address"].clone(), json!("hot"), json!(self.dest)],
            &self.wallet,
        );
        original.save(self.dir.path()).unwrap();
        hot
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
    assert!(row["spendVerificationPending"].is_boolean());
    assert!(row["reuseWarning"]
        .as_str()
        .unwrap()
        .contains("Do not reuse"));
}

fn assert_confirmed(row: &Value, txid: Hash256, height: i32, block: Hash256) {
    assert_eq!(row["archived"], true);
    assert!(row["pendingSpendTxid"].is_null());
    assert!(row["pendingSpendBranch"].is_null());
    assert_eq!(row["spentTxid"], hash256_to_hex(&txid));
    assert_eq!(row["spentHeight"], height);
    assert_eq!(row["spentBlockHash"], hash256_to_hex(&block));
    assert_eq!(row["preimageExposed"], true);
    assert_eq!(row["spendVerificationPending"], false);
}

#[test]
fn encrypted_ssp_only_deposits_migrate_on_signing_and_retain_disclosure() {
    check_ssp_only_recovery(true);
}

#[test]
fn unencrypted_ssp_only_deposits_migrate_on_signing_and_retain_disclosure() {
    check_ssp_only_recovery(false);
}

fn check_ssp_only_recovery(encrypted: bool) {
    use crate::ssp::SspVaultState;
    for multisig in [false, true] {
        let f = Fixture::new(ChainStateOptions::standard());
        let dir = f.dir.path();
        let seed = [0x45; 32];
        let mut legacy = PqVaultStore::from_seed(&seed).unwrap();
        let mut ssp = SspVaultState::from_seed(&seed, None).unwrap();
        if multisig {
            legacy
                .allocate_deterministic_multisig(f.params.network, 1)
                .unwrap();
        } else {
            legacy
                .allocate_deterministic_single(f.params.network, 1)
                .unwrap();
        }
        legacy.vaults[0].archived = true;
        let record = &legacy.vaults[0];
        let script = hash_script(record);
        f.fund(script.clone());
        ssp.next_pq_single_index = legacy.next_single_index;
        ssp.next_pq_multisig_index = legacy.next_multisig_index;
        ssp.pq_vaults.push(record.clone());
        ssp.save_with_wallet(dir, &f.wallet.lock().unwrap())
            .unwrap();
        if encrypted {
            rpc_encryptwallet(&f.wallet, vec![json!("legacy-ssp-passphrase")]).unwrap();
        }

        let ssp_path = SspVaultState::path_for(dir);
        let original = fs::read(&ssp_path).unwrap();
        let view = PqVaultStore::load_readonly(dir).unwrap().unwrap();
        assert_eq!(view.is_sealed(), encrypted);
        let row = f.hash_row();
        assert_eq!(row["address"], record.address);
        assert_eq!(row["archived"], true);
        assert_eq!(row["utxos"], 1);
        let args = if encrypted {
            assert_eq!(
                rpc_getpqseed(&f.wallet, vec![]).unwrap_err().code,
                RPC_WALLET_UNLOCK_NEEDED
            );
            f.wallet
                .lock()
                .unwrap()
                .walletpassphrase("legacy-ssp-passphrase", 600)
                .unwrap();
            vec![]
        } else {
            vec![json!(false), json!(false), json!(true)]
        };
        let backup = rpc_getpqseed(&f.wallet, args).unwrap();
        assert!(backup["masterSeedHex"] == legacy.master_seed_hex);
        assert_eq!(backup["vaultFile"], ssp_path.display().to_string());
        assert!(fs::read(&ssp_path).unwrap() == original);
        assert!(!PqVaultStore::path_for(dir).exists());

        let txid = if multisig {
            let (op, coin) = f
                .chain
                .scan_utxos_for_scripts(&[script])
                .unwrap()
                .pop()
                .unwrap();
            let signed = rpc_spendpqmultisigvault(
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
                    json!(record.preimages_hex[0]),
                    json!(record.preimages_hex[1]),
                    json!(record.redeem_script_hex),
                ],
                &f.params,
                &broadcast::channel(8).0,
            )
            .unwrap();
            assert_eq!(signed["broadcast"], false);
            signed["txid"].as_str().unwrap().to_owned()
        } else {
            // An encrypted record still carries its original SSP ciphertext.
            let tx = f.sweep_record(&view.vaults[0], 10_000);
            hash256_to_hex(&tx.txid().unwrap())
        };
        let stored = PqVaultStore::load(dir).unwrap().unwrap();
        assert_eq!(stored.is_sealed(), encrypted);
        assert_eq!(stored.has_unsealed_secrets(), !encrypted);
        assert!(stored.spends[&record.address].preimage_exposed);
        assert_eq!(
            stored.spends[&record.address].attempted_txid.as_deref(),
            Some(txid.as_str())
        );
        let _pq = crate::pq_vault::pq_vault_lock().lock().unwrap();
        let _ssp = crate::ssp::ssp_vault_lock().lock().unwrap();
        let guard = f.wallet.lock().unwrap();
        let migrated = PqVaultStore::load_for_backup_with_wallet(dir, &guard)
            .unwrap()
            .unwrap();
        assert!(migrated.master_seed_hex == legacy.master_seed_hex);
        assert!(migrated.vaults[0].preimages_hex == record.preimages_hex);
        let remaining = SspVaultState::load_unsealed_with_wallet(dir, &guard)
            .unwrap()
            .unwrap();
        assert!(remaining.pq_vaults.is_empty());
        assert!(remaining.master_seed_hex == ssp.master_seed_hex);
    }
}

#[test]
fn recovery_finds_a_legacy_hd_deposit_without_a_local_sidecar() {
    let f = Fixture::new(ChainStateOptions::standard());
    let seed = f
        .wallet
        .lock()
        .unwrap()
        .derive_hd_pq_master_seed()
        .unwrap()
        .unwrap();
    let (vault, _) =
        crate::pq_vault::derive_pq_single_vault(seed.as_ref(), 4, f.params.network).unwrap();
    f.fund(vault.script_pubkey.clone());
    assert!(!PqVaultStore::path_for(f.dir.path()).exists());
    let result =
        recover_pq_vaults_from_seed(&f.chain, &f.mp, &f.wallet, None, 2, 6, f.params.network)
            .unwrap();
    assert_eq!(result.recovered_count, 1);
    assert_eq!(result.funded_count, 1);
    assert_eq!(result.vaults[0].address, vault.address);
    let saved = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert_eq!((saved.next_single_index, saved.next_multisig_index), (5, 0));
    assert_eq!(saved.vaults.len(), 1);
    assert_eq!(saved.spends.len(), 1);
    assert!(saved.master_seed_hex == hex_bytes(seed.as_ref()));
    assert_eq!(
        saved.hd_fingerprint_hex,
        f.wallet.lock().unwrap().hd_fingerprint_hex()
    );
}

#[test]
fn late_first_reconcile_confirms_sweep_without_indexes() {
    for delay in [0, 40] {
        let f = Fixture::new(ChainStateOptions::standard());
        f.hash_vault(false);
        let attempt = f.height();
        let tx = f.sweep(10_000);
        let id = tx.txid().unwrap();
        assert_eq!(tx.expiry_height, attempt as u32 + 41);
        f.advance(delay);
        let block = f.mine(vec![], vec![tx]);
        let height = f.height();
        f.advance(70);
        assert!(!f.chain.has_block_undo(&block).unwrap());
        let row = f.hash_row();
        assert_eq!(row["attemptHeight"], attempt);
        assert_confirmed(&row, id, height, block);
    }
}

#[test]
fn unreadable_anchor_then_65_blocks_reconfirms() {
    let f = Fixture::new(ChainStateOptions::standard());
    let vault = f.hash_vault(false);
    let tx = f.sweep(10_000);
    let id = tx.txid().unwrap();
    let block = f.mine(vec![], vec![tx]);
    let height = f.height();
    assert_confirmed(&f.hash_row(), id, height, block);
    // Remove the new signing hint to exercise pre-upgrade records too.
    let mut sidecar = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    let address = vault.address.as_str();
    sidecar.spends.get_mut(address).unwrap().attempt_height = None;
    sidecar.vaults[0].archived = false;
    sidecar.save(f.dir.path()).unwrap();
    let entry = f.chain.block_index_entry(&block).unwrap().unwrap();
    let store = f.chain.store();
    store.delete(Column::BlockIndex, &block).unwrap();
    let row = f.hash_row();
    assert_unconfirmed(&row);
    assert_eq!(row["spendVerificationPending"], true);
    let saved = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    let hint = saved.spends[address].verification_hint.as_ref().unwrap();
    assert_eq!(hint.height, height as u32);
    assert_eq!(hint.block_hash, hash256_to_hex(&block));
    store
        .put(Column::BlockIndex, &block, &entry.encode())
        .unwrap();
    f.advance(65);
    // A readable spend still needs the origin after the undo window.
    let funding = f.chain.height_hash(1).unwrap().unwrap();
    let origin = f.chain.block_index_entry(&funding).unwrap().unwrap();
    store.delete(Column::BlockIndex, &funding).unwrap();
    let row = f.hash_row();
    assert_unconfirmed(&row);
    assert_eq!(row["spendVerificationPending"], true);
    store
        .put(Column::BlockIndex, &funding, &origin.encode())
        .unwrap();
    assert_confirmed(&f.hash_row(), id, height, block);
    let saved = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert!(!saved.vaults[0].archived, "manual unarchive must survive");
}

#[test]
fn chain_behind_anchor_keeps_locator() {
    let f = Fixture::new(ChainStateOptions::standard());
    f.hash_vault(false);
    let tx = f.sweep(10_000);
    let id = tx.txid().unwrap();
    let block = f.mine(vec![], vec![tx.clone()]);
    let height = f.height();
    let descendant = f.mine(vec![], vec![]);
    assert_confirmed(&f.hash_row(), id, height, block);
    f.disconnect(descendant);
    f.disconnect(block);
    let row = f.hash_row();
    assert_unconfirmed(&row);
    assert_eq!(row["spendVerificationPending"], true);
    assert_eq!(f.mine(vec![], vec![tx]), block);
    assert_eq!(f.mine(vec![], vec![]), descendant);
    f.advance(65);
    assert_confirmed(&f.hash_row(), id, height, block);
}

#[test]
fn different_active_hash_retires_locator_but_never_disclosure() {
    let f = Fixture::new(ChainStateOptions::standard());
    f.hash_vault(false);
    let tx = f.sweep(10_000);
    let id = tx.txid().unwrap();
    let block = f.mine(vec![], vec![tx]);
    assert_confirmed(&f.hash_row(), id, f.height(), block);
    f.disconnect(block);
    assert_ne!(f.mine(vec![], vec![]), block);
    let row = f.hash_row();
    assert_unconfirmed(&row);
    assert_eq!(row["spendVerificationPending"], false);
    assert!(row["reuseWarning"]
        .as_str()
        .unwrap()
        .contains("Do not reuse"));
}

#[test]
fn more_than_128_sweep_heights_stay_confirmed() {
    let f = Fixture::new(ChainStateOptions::standard());
    let mut store =
        PqVaultStore::load_or_create_with_wallet(f.dir.path(), &f.wallet.lock().unwrap()).unwrap();
    for _ in 0..129 {
        let (spec, _) = store
            .allocate_deterministic_single(f.params.network, 0)
            .unwrap();
        f.mine(spec.script_pubkey.clone(), vec![]);
    }
    store.save(f.dir.path()).unwrap();
    f.advance(COINBASE_MATURITY - 1);
    let mut proofs = Vec::new();
    for vault in &store.vaults {
        let tx = f.sweep_record(vault, 10_000);
        let id = tx.txid().unwrap();
        let block = f.mine(vec![], vec![tx]);
        proofs.push((id, f.height(), block));
    }
    for _ in 0..2 {
        f.advance(65);
        let list =
            rpc_listpqvaults(&f.chain, &f.mp, &f.wallet, vec![json!(true)], &f.params).unwrap();
        assert_eq!(list["archivedCount"], 129);
        for (i, &(id, height, block)) in proofs.iter().enumerate() {
            assert_confirmed(&list["vaults"][i], id, height, block);
        }
    }
}

#[test]
fn hash_conflict_disconnect_replacement_and_refunding_without_indexes() {
    let f = Fixture::new(ChainStateOptions::standard());
    f.fund(incoming_deposit_script(f.params.network));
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
    assert!(
        recover_different_seed(&f.chain, &f.mp, &f.wallet, f.params.network)
            .unwrap_err()
            .contains("vaults still hold")
    );
    let block = f.mine(vec![], vec![b]);
    assert_confirmed(&f.hash_row(), bid, f.height(), block);
    // Even an immature fresh deposit prevents automatic archival.
    let deposit = f.mine(hash_script(&vault), vec![]);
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
    let script = hash_script(&vault);
    f.fund(script.clone());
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
                json!(vault.preimages_hex[0]),
                json!(vault.redeem_script_hex),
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
    f.fund(incoming_deposit_script(f.params.network));
    let vault = legacy_hash_vault(&f.wallet, f.params.network, false);
    f.mine(hash_script(&vault), vec![]);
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
    assert!(
        recover_different_seed(&f.chain, &f.mp, &f.wallet, f.params.network)
            .unwrap_err()
            .contains("vaults still hold")
    );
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
fn tui_rechecks_a_late_timelock_sweep_before_showing_its_branch() {
    let f = Fixture::new(ChainStateOptions::standard());
    let vault = f.clawback();
    let attempt = f.height();
    let tx = f.spend_timelock(
        vec![vault["address"].clone(), json!("hot"), json!(f.dest)],
        &f.wallet,
    );
    let id = tx.txid().unwrap();
    let block = f.mine(vec![], vec![tx]);
    f.advance(70);
    let snapshot =
        || crate::tui_features::load_timelock_snapshot(&f.chain, &f.mp, &f.wallet, f.height(), 0);
    let confirmed = snapshot();
    assert_eq!(confirmed.error, None);
    let row = &confirmed.rows[0];
    assert_eq!(row.spent_txid, Some(hash256_to_hex(&id)));
    assert_eq!(row.spent_branch, Some(Branch::HotDelayed));
    assert!(row.archived && row.preimage_exposed);
    assert!(!row.pending_spend && !row.verification_pending);
    assert_eq!(f.timelock_row()["attemptHeight"], attempt);

    f.chain.store().delete(Column::BlockIndex, &block).unwrap();
    let missing = snapshot();
    assert_eq!(missing.error, None);
    let row = &missing.rows[0];
    assert!(row.spent_txid.is_none() && row.spent_branch.is_none());
    assert!(!row.archived && row.verification_pending && row.preimage_exposed);
    assert_unconfirmed(&f.timelock_row());
}

#[test]
fn tui_alarm_snapshot_persists_external_exposure() {
    let f = Fixture::new(ChainStateOptions::standard());
    let tx = f.external_opening();
    rpc_encryptwallet(&f.wallet, vec![json!("regtest-vault-passphrase")]).unwrap();
    let sealed = PqTimelockVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert!(sealed.vaults[0].is_sealed());
    assert!(f.wallet.lock().unwrap().require_unlocked_ref().is_err());
    f.submit(&tx);
    let snapshot =
        || crate::tui_features::load_timelock_snapshot(&f.chain, &f.mp, &f.wallet, f.height(), 0);
    let live = snapshot();
    assert_eq!(live.error, None);
    assert_eq!(live.alerts.len(), 1);
    assert!(live.rows[0].preimage_exposed);
    assert!(!live.rows[0].pending_spend);
    f.mp.lock().unwrap().remove(&tx.txid().unwrap());
    let after = snapshot();
    assert!(after.alerts.is_empty());
    assert!(after.rows[0].preimage_exposed);
    let persisted = PqTimelockVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert_eq!(sealed.integrity_mac_hex, persisted.integrity_mac_hex);
    assert!(persisted.vaults[0].is_sealed());
    assert!(sealed.vaults[0].delayed_preimage_hex == persisted.vaults[0].delayed_preimage_hex);
    let row = f.timelock_row();
    assert_unconfirmed(&row);
    assert_eq!(row["exposedBranches"], json!(["hot"]));
    assert!(row["reuseWarning"]
        .as_str()
        .unwrap()
        .contains("Do not reuse"));
}

#[test]
fn alarm_poll_reuses_empty_blocks_and_rescans_a_replaced_height() {
    let f = Fixture::new(ChainStateOptions::standard());
    let tx = f.external_opening();
    let store = PqTimelockVaultStore::load(f.dir.path()).unwrap().unwrap();
    let vault = &store.vaults[0];
    let target = evidence::Target::new(
        &vault.address,
        &vault.redeem_script_hex,
        Some(vault.kind),
        f.params.network,
    )
    .unwrap();
    let targets = HashMap::from([(target.script.clone(), target)]);
    let scan = || evidence::find(&f.chain, Some(f.height()), &targets, true).unwrap();
    let empty = f.mine(vec![], vec![]);
    assert_eq!(scan().body_reads, f.height() as usize);
    assert_eq!(scan().body_reads, 0);
    f.disconnect(empty);
    let block = f.mine(vec![], vec![tx]);
    let replaced = scan();
    assert_eq!(replaced.body_reads, 1);
    assert_eq!(replaced.hits[&vault.address][0].block_hash, block);
    // A previous positive result cannot mask a pruned or unreadable body.
    f.chain.store().delete(Column::BlockIndex, &block).unwrap();
    let missing = scan();
    assert_eq!(missing.unreadable_heights, 1);
    assert!(missing.hits.is_empty());
}

#[test]
fn external_branch_spend_alarms_after_undo_expiry_without_indexes() {
    let f = Fixture::new(ChainStateOptions::standard());
    let tx = f.external_opening();
    let block = f.mine(vec![], vec![tx]);
    let height = f.height();
    f.advance(45);
    assert!(!f.chain.has_block_undo(&block).unwrap());
    let alarms = || rpc_checkpqvaultalarms(&f.chain, &f.mp, &f.wallet, vec![]).unwrap();
    let store = f.chain.store();
    let entry = f.chain.block_index_entry(&block).unwrap().unwrap();
    store.delete(Column::BlockIndex, &block).unwrap();
    let partial = alarms();
    assert_eq!(partial["unreadableHeights"], 1);
    assert_eq!(partial["historyLimited"], false);
    assert_eq!(partial["alertCount"], 0);
    assert_eq!(f.timelock_row()["preimageExposed"], false);
    store
        .put(Column::BlockIndex, &block, &entry.encode())
        .unwrap();
    let result = alarms();
    assert_eq!(result["unreadableHeights"], 0);
    assert_eq!(result["alertCount"], 1);
    let alert = &result["alerts"][0];
    assert_eq!(alert["branch"], "hot_delayed");
    assert_eq!(alert["block_height"], height);
    assert_eq!(alert["prevoutVerified"], false);
    assert_eq!(alert["confirmed"], false);
    assert!(alert["value_zat"].is_null());
    assert!(alert["message"].as_str().unwrap().contains("unverified"));
    let row = f.timelock_row();
    assert_unconfirmed(&row);
    assert_eq!(row["exposedBranches"], json!(["hot"]));
    f.advance(499 - 45);
    assert_eq!(alarms()["alertCount"], 1);
    f.advance(1);
    assert_eq!(alarms()["alertCount"], 0);
    assert_unconfirmed(&f.timelock_row());
}

#[test]
fn seed_recovery_marks_exposure_when_history_exceeds_scan_bound() {
    let f = Fixture::new(ChainStateOptions::full());
    let vault = legacy_hash_vault(&f.wallet, f.params.network, false);
    let script = hash_script(&vault);
    let mut coinbase = build_coinbase_tx(1, &f.params, script);
    let mut output = coinbase.vout.remove(0);
    let deposits = 2 * MAX_SWEEP_INPUTS + 1;
    output.value /= deposits as i64;
    coinbase.vout.extend(vec![output; deposits]);
    connect_regtest_block(&f.chain, &f.params, 1, vec![coinbase]);
    f.advance(COINBASE_MATURITY - 1);
    let spend = f.sweep(10_000);
    assert_eq!(spend.vin.len(), MAX_SWEEP_INPUTS);
    f.mine(vec![], vec![spend]);
    let mut seed = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    seed.vaults.clear();
    seed.spends.clear();
    seed.save(f.dir.path()).unwrap();
    recover_pq_vaults_from_seed(&f.chain, &f.mp, &f.wallet, None, 2, 0, f.params.network).unwrap();
    let row = f.hash_row();
    assert_unconfirmed(&row);
    assert_eq!(row["exposureUnknown"], false);
    let recovered = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert!(recovered.spends[&vault.address].attempted_txid.is_none());
}

fn exceed_address_history_budget(f: &Fixture, script: Vec<u8>) {
    let height = f.height() + 1;
    let mut coinbase = build_coinbase_tx(height, &f.params, script);
    let mut output = coinbase.vout.remove(0);
    let count = evidence::MAX_DELTAS + 1;
    output.value /= count as i64;
    coinbase.vout.extend(vec![output; count]);
    connect_regtest_block(&f.chain, &f.params, height, vec![coinbase]);
}

#[test]
fn limited_history_rotates_to_a_deferred_spend_and_retains_its_proof_hint() {
    let f = Fixture::new(ChainStateOptions::full());
    let mut vaults = [
        legacy_hash_vault(&f.wallet, f.params.network, false),
        legacy_hash_vault(&f.wallet, f.params.network, false),
    ];
    // The planner visits scripts in byte order. Make the earlier one exceed
    // the budget so the later one must be reached on the second request.
    vaults.sort_by_key(hash_script);
    let [busy, later] = vaults;
    let address = later.address.as_str();
    f.fund(hash_script(&later));
    let sidecar = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    let record = sidecar
        .vaults
        .iter()
        .find(|v| v.address == address)
        .unwrap();
    let tx = f.sweep_record(record, 10_000);
    let txid = tx.txid().unwrap();
    let block = f.mine(vec![], vec![tx]);
    let height = f.height();
    let read = || {
        let result =
            rpc_listpqvaults(&f.chain, &f.mp, &f.wallet, vec![json!(true)], &f.params).unwrap();
        result["vaults"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["address"] == address)
            .unwrap()
            .clone()
    };
    assert_confirmed(&read(), txid, height, block);
    f.advance(65);
    exceed_address_history_budget(&f, hash_script(&busy));
    let mut sidecar = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    // A legacy attempt without input details must use address history.
    sidecar
        .spends
        .entry(busy.address.clone())
        .or_default()
        .attempted_txid = Some(hash256_to_hex(&[19; 32]));
    sidecar.save(f.dir.path()).unwrap();

    let deferred = read();
    assert_unconfirmed(&deferred);
    assert_eq!(deferred["spendVerificationPending"], true);
    let saved = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    let spend = &saved.spends[address];
    assert!(spend.scan_deferred);
    assert!(spend.preimage_exposed);
    let hint = spend.verification_hint.as_ref().unwrap();
    assert_eq!(hint.height, height as u32);
    assert_eq!(hint.txid, hash256_to_hex(&txid));
    assert_eq!(hint.block_hash, hash256_to_hex(&block));

    assert_confirmed(&read(), txid, height, block);
    let saved = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
    assert!(!saved.spends[address].scan_deferred);
    assert!(saved.spends[address].verification_hint.is_none());
}

#[test]
fn limited_history_alarms_still_report_recent_openings() {
    let f = Fixture::new(ChainStateOptions::full());
    let tx = f.external_opening();
    let txid = tx.txid().unwrap();
    f.mine(vec![], vec![tx]);
    let opened_at = f.height();
    let sidecar = PqTimelockVaultStore::load(f.dir.path()).unwrap().unwrap();
    let script = address_to_script_pubkey(&sidecar.vaults[0].address, f.params.network).unwrap();
    exceed_address_history_budget(&f, script);
    let result = rpc_checkpqvaultalarms(&f.chain, &f.mp, &f.wallet, vec![]).unwrap();
    assert_eq!(result["historyLimited"], true);
    assert_eq!(result["unreadableHeights"], 0);
    assert_eq!(result["alertCount"], 1);
    assert_eq!(result["alerts"][0]["txid"], hash256_to_hex(&txid));
    assert_eq!(result["alerts"][0]["block_height"], opened_at);
    assert_eq!(result["alerts"][0]["branch"], "hot_delayed");
}

#[test]
fn seed_recovery_reports_unknown_when_even_the_disclosure_scan_is_exhausted() {
    let f = Fixture::new(ChainStateOptions::full());
    let vault = legacy_hash_vault(&f.wallet, f.params.network, false);
    let script = hash_script(&vault);
    exceed_address_history_budget(&f, script);
    let summary = rpc_recoverpqvaults(
        &f.chain,
        &f.mp,
        &f.wallet,
        vec![Value::Null, json!(2)],
        &f.params,
    )
    .unwrap();
    assert!(summary["warning"].as_str().unwrap().contains("scan limit"));
    let row = f.hash_row();
    assert_eq!(summary["vaults"][0]["reuseWarning"], row["reuseWarning"]);
    assert_eq!(row["exposureUnknown"], true);
    assert!(row["reuseWarning"]
        .as_str()
        .unwrap()
        .contains("Do not reuse"));
    assert!(row["spentTxid"].is_null());
    assert_eq!(row["archived"], false);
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
    assert_eq!(alarms["alerts"][0]["prevoutVerified"], true);
    assert_eq!(alarms["alerts"][0]["branch"], "hot_delayed");
    let row = f.timelock_row();
    assert_confirmed(&row, id, f.height(), block);
    assert_eq!(row["spentBranch"], "hot");
    f.chain.store().delete(Column::BlockIndex, &block).unwrap();
    assert_unconfirmed(&f.timelock_row());
}

#[test]
fn clean_unindexed_recovery_without_a_count_warns_and_retains_no_unused_addresses() {
    for options in [ChainStateOptions::standard(), ChainStateOptions::lite()] {
        let f = Fixture::new(options);
        let summary = rpc_recoverpqvaults(
            &f.chain,
            &f.mp,
            &f.wallet,
            vec![Value::Null, json!(2), json!(0)],
            &f.params,
        )
        .unwrap();
        assert_eq!(summary["addressIndexEnabled"], false);
        assert_eq!(summary["recoveredCount"], 0);
        assert_eq!(summary["vaults"], json!([]));
        let warning = summary["warning"].as_str().unwrap();
        assert!(warning.contains("addressindex") && warning.contains("force_count"));
        assert!(!PqVaultStore::path_for(f.dir.path()).exists());
    }
}

#[test]
fn unindexed_recovery_persists_unknown_disclosure_for_retained_addresses_only() {
    for options in [ChainStateOptions::standard(), ChainStateOptions::lite()] {
        let f = Fixture::new(options);
        // Existing records survive without live coins. The extra scan range
        // must not create a fresh deposit address in either derivation path.
        legacy_hash_vault(&f.wallet, f.params.network, false);
        legacy_hash_vault(&f.wallet, f.params.network, true);
        let recover = || {
            rpc_recoverpqvaults(
                &f.chain,
                &f.mp,
                &f.wallet,
                vec![Value::Null, json!(2), json!(3)],
                &f.params,
            )
            .unwrap()
        };
        let summary = recover();
        assert_eq!(summary["addressIndexEnabled"], false);
        let rows = summary["vaults"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        let mut disk = PqVaultStore::load(f.dir.path()).unwrap().unwrap();
        assert_eq!(disk.spends.len(), rows.len());
        for row in rows {
            let address = row["address"].as_str().unwrap();
            assert!(disk.spends[address].exposure_unknown);
            assert_eq!(row["exposureUnknown"], true);
            assert!(row["reuseWarning"]
                .as_str()
                .unwrap()
                .contains("Do not reuse"));
        }
        let address = rows[0]["address"].as_str().unwrap();
        disk.spends.get_mut(address).unwrap().expose(None);
        disk.save(f.dir.path()).unwrap();
        let retried = recover();
        assert_eq!(retried["vaults"][0]["exposureUnknown"], false);
        assert!(retried["vaults"][0]["reuseWarning"]
            .as_str()
            .unwrap()
            .contains("Preimage exposed"));
        let row = f.hash_row();
        assert_eq!(row["preimageExposed"], true);
        assert_eq!(row["exposureUnknown"], false);
        assert!(row["spentTxid"].is_null());
        assert_eq!(row["archived"], false);
    }
}
