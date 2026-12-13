use super::*;
use crate::rpc::tests::{setup_regtest_chainstate, temp_data_dir};
use fluxd_chainstate::{address_index, flatfiles::FlatFileStore, index::ChainIndex, utxo};
use fluxd_storage::{
    memory::MemoryStore, Column, KeyValueStore, PrefixVisitor, ReadSnapshot, ScanResult,
    StoreError, WriteBatch,
};

#[test]
fn rpc_timelock_rejects_out_of_range_delay_and_locked_import_or_kit_export() {
    let (chain, params, dir) = setup_regtest_chainstate();
    let wallet = Mutex::new(Wallet::load_or_create(&dir, params.network).unwrap());
    let external = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
    let delay = crate::pq_timelock::LOCKTIME_THRESHOLD;
    let err = rpc_createpqclawbackvault(
        &chain,
        &wallet,
        vec![json!(delay), json!(external)],
        &params,
    )
    .unwrap_err();
    assert_eq!(err.code, RPC_INVALID_PARAMETER);
    assert!(!PqTimelockVaultStore::path_for(&dir).exists());

    let export = rpc_createpqinheritancevault(&chain, &wallet, vec![json!(500)], &params).unwrap();
    let owner: BranchRecoveryBackup =
        serde_json::from_value(export["ownerRecoveryBackup"].clone()).unwrap();
    let backup = BackupFolder::open(&dir).unwrap();
    wallet
        .lock()
        .unwrap()
        .encryptwallet("disposable backup test")
        .unwrap();
    let path = PqTimelockVaultStore::path_for(&dir);
    let sealed = fs::read(&path).unwrap();
    let err = rpc_importpqtimelockvault(&wallet, vec![export["heirRecoveryKit"].clone()], &params)
        .unwrap_err();
    assert_eq!(err.code, RPC_WALLET_UNLOCK_NEEDED);
    let err = backup
        .write(&wallet.lock().unwrap(), &owner, &export["heirRecoveryKit"])
        .unwrap_err();
    assert!(err.contains("Wallet locked during backup"));
    assert!(!dir.join(&owner.vault_address).exists());
    assert!(fs::read(path).unwrap() == sealed);
    fs::remove_dir_all(dir).unwrap();
}

// Run a single deterministic state change during the confirmed-input scan,
// after resolving the signing key and before the first signature.
#[derive(Default)]
struct ScanStore {
    inner: MemoryStore,
    during_scan: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl KeyValueStore for ScanStore {
    fn scan_prefix(&self, column: Column, prefix: &[u8]) -> Result<ScanResult, StoreError> {
        let rows = self.inner.scan_prefix(column, prefix)?;
        if column == Column::AddressOutpoint && !rows.is_empty() {
            let action = self.during_scan.lock().unwrap().take();
            if let Some(run) = action {
                run();
            }
        }
        Ok(rows)
    }
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(column, key)
    }
    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.inner.put(column, key, value)
    }
    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
        self.inner.delete(column, key)
    }
    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        self.inner.for_each_prefix(column, prefix, visitor)
    }
    fn snapshot(&self) -> Box<dyn ReadSnapshot> {
        self.inner.snapshot()
    }
    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        self.inner.write_batch(batch)
    }
}

#[test]
fn rpc_timelock_rechecks_wallet_and_tip_after_resolving_signing_material() {
    let dir = temp_data_dir("timelock-input-scan");
    let store = Arc::new(ScanStore::default());
    let blocks = FlatFileStore::new(dir.join("blocks"), 1024 * 1024).unwrap();
    let undo = FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 1024 * 1024).unwrap();
    let chain = ChainState::new(store.clone(), blocks, undo);
    let params = fluxd_consensus::params::chain_params(Network::Regtest);
    let flags = ValidationFlags::default();
    crate::ensure_genesis(&chain, &params, &flags, None, &Mutex::new(())).unwrap();
    let wallet = Arc::new(Mutex::new(
        Wallet::load_or_create(&dir, params.network).unwrap(),
    ));
    let pass = "disposable scan test";
    wallet.lock().unwrap().encryptwallet(pass).unwrap();
    wallet.lock().unwrap().walletpassphrase(pass, 600).unwrap();
    let dest = wallet.lock().unwrap().generate_new_address(true).unwrap();
    let vault = rpc_createpqinheritancevault(&chain, &wallet, vec![json!(500)], &params).unwrap();
    let script = bytes_from_hex(vault["scriptPubKey"].as_str().unwrap()).unwrap();
    let op = OutPoint {
        hash: [11; 32],
        index: 0,
    };
    let coin = utxo::UtxoEntry {
        value: COIN,
        script_pubkey: script.clone(),
        height: 0,
        tx_version: None,
        is_coinbase: false,
    };
    let mut batch = WriteBatch::new();
    batch.put(
        Column::Utxo,
        utxo::outpoint_key_bytes(&op).as_bytes(),
        coin.encode(),
    );
    batch.put(
        Column::AddressOutpoint,
        address_index::address_outpoint_key(&script, &op).unwrap(),
        [],
    );
    chain.commit_batch(batch).unwrap();

    let mempool = Mutex::new(Mempool::new(4 * 1024 * 1024));
    let (announce, mut rx) = broadcast::channel(8);
    let spend = || {
        rpc_spendpqtimelockvault(
            &chain,
            &mempool,
            &MempoolPolicy::standard(1000, true),
            &MempoolMetrics::default(),
            &Mutex::new(FeeEstimator::new(1000)),
            &flags,
            &wallet,
            vec![vault["address"].clone(), json!("owner"), json!(dest)],
            &params,
            &announce,
        )
    };
    let path = PqTimelockVaultStore::path_for(&dir);
    let original = fs::read(&path).unwrap();
    let local_wallet = wallet.clone();
    *store.during_scan.lock().unwrap() = Some(Box::new(move || {
        local_wallet.try_lock().unwrap().walletlock().unwrap();
    }));
    assert_eq!(spend().unwrap_err().code, RPC_WALLET_UNLOCK_NEEDED);
    assert!(store.during_scan.lock().unwrap().is_none());
    assert!(fs::read(&path).unwrap() == original);

    wallet.lock().unwrap().walletpassphrase(pass, 600).unwrap();
    let index = ChainIndex::new(store.clone());
    let genesis = chain.best_block().unwrap().unwrap().hash;
    let mut header = chain.header_entry(&genesis).unwrap().unwrap();
    header.height = 1;
    header.prev_hash = genesis;
    let mut tip = WriteBatch::new();
    index.put_header(&mut tip, &[27; 32], &header);
    index.set_best_block(&mut tip, &[27; 32]);
    let weak = Arc::downgrade(&store);
    *store.during_scan.lock().unwrap() = Some(Box::new(move || {
        weak.upgrade().unwrap().write_batch(&tip).unwrap();
    }));
    let err = spend().unwrap_err();
    assert_eq!(err.code, RPC_TRANSACTION_ERROR);
    assert!(err.message.contains("tip changed") && err.message.contains("Retry"));
    assert!(store.during_scan.lock().unwrap().is_none());
    assert!(fs::read(&path).unwrap() == original);
    assert!(mempool.lock().unwrap().txids().is_empty());
    assert!(rx.try_recv().is_err());
    fs::remove_dir_all(dir).unwrap();
}
