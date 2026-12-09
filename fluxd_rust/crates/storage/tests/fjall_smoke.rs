#![cfg(feature = "fjall")]

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_storage::fjall::FjallStore;
use fluxd_storage::{Column, KeyValueStore, WriteBatch};

#[test]
fn fjall_smoke_roundtrip() {
    let mut dir = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    dir.push(format!("fluxd_fjall_smoke_{nanos}"));

    let store = FjallStore::open(&dir).expect("open fjall");
    store.put(Column::Meta, b"key", b"value").expect("put");
    assert_eq!(
        store.get(Column::Meta, b"key").expect("get"),
        Some(b"value".to_vec())
    );

    store
        .put(Column::Meta, b"prefix:1", b"a")
        .expect("put prefix");
    store
        .put(Column::Meta, b"prefix:2", b"b")
        .expect("put prefix");
    let mut keys = HashSet::new();
    for (key, value) in store.scan_prefix(Column::Meta, b"prefix:").expect("scan") {
        keys.insert((key, value));
    }
    assert_eq!(
        keys,
        HashSet::from([
            (b"prefix:1".to_vec(), b"a".to_vec()),
            (b"prefix:2".to_vec(), b"b".to_vec()),
        ])
    );

    let mut batch = WriteBatch::new();
    batch.put(Column::Meta, b"batch", b"ok");
    batch.delete(Column::Meta, b"key");
    store.write_batch(&batch).expect("batch commit");

    assert!(store.get(Column::Meta, b"key").expect("get").is_none());
    assert_eq!(
        store.get(Column::Meta, b"batch").expect("get"),
        Some(b"ok".to_vec())
    );
    assert!(store.has_prefix(Column::Meta, b"prefix:").expect("has_prefix"));
    assert!(!store.has_prefix(Column::Meta, b"missing:").expect("has_prefix"));

    // Cross-keyspace MVCC ReadSnapshot must stay isolated from subsequent writes.
    let snap = store.snapshot();
    let mut batch2 = WriteBatch::new();
    batch2.put(Column::Meta, b"batch", b"mutated");
    batch2.put(Column::Utxo, b"utxo1", b"after_snap");
    store.write_batch(&batch2).expect("batch2 commit");

    assert_eq!(
        snap.get(Column::Meta, b"batch").expect("snap meta"),
        Some(b"ok".to_vec())
    );
    assert_eq!(
        snap.get(Column::Utxo, b"utxo1").expect("snap utxo"),
        None
    );
    assert_eq!(
        store.get(Column::Utxo, b"utxo1").expect("live utxo"),
        Some(b"after_snap".to_vec())
    );
    drop(snap);

    // Sync, reopen, and verify durability across restarts.
    store.sync().expect("sync");
    drop(store);

    let reopened = FjallStore::open(&dir).expect("reopen fjall");
    assert_eq!(
        reopened.get(Column::Meta, b"batch").expect("reopened meta"),
        Some(b"mutated".to_vec())
    );
    assert_eq!(
        reopened.get(Column::Utxo, b"utxo1").expect("reopened utxo"),
        Some(b"after_snap".to_vec())
    );
    drop(reopened);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fjall_per_keyspace_memtable_tuning_reduces_cold_budget() {
    let opts = fluxd_storage::fjall::FjallOptions {
        memtable_bytes: Some(64 * 1024 * 1024),
        ..Default::default()
    };
    assert_eq!(opts.memtable_size_for_column(Column::Utxo), 64 * 1024 * 1024);
    assert_eq!(
        opts.memtable_size_for_column(Column::HeaderIndex),
        8 * 1024 * 1024
    );
    assert_eq!(opts.memtable_size_for_column(Column::Meta), 2 * 1024 * 1024);
    assert_eq!(
        opts.memtable_size_for_column(Column::FluxnodeDelegates),
        2 * 1024 * 1024
    );
    // Total budget across 21 columns is ~518 MiB instead of 21 * 64 = 1344 MiB.
    assert!(opts.total_memtable_budget_bytes() < 600 * 1024 * 1024);
}

#[test]
fn fjall_reset_columns_clears_only_requested_keyspaces() {
    let mut dir = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    dir.push(format!("fluxd_fjall_reset_{nanos}"));

    {
        let store = FjallStore::open(&dir).expect("open");
        store
            .put(Column::TxIndex, b"tx1", b"loc1")
            .expect("put txindex");
        store.put(Column::Utxo, b"utxo1", b"val1").expect("put utxo");
        store.sync().expect("sync");
    }

    let opts = fluxd_storage::fjall::FjallOptions {
        reset_columns: vec![Column::TxIndex],
        ..Default::default()
    };
    let reopened = FjallStore::open_with_options(&dir, opts).expect("reopen");
    assert_eq!(reopened.get(Column::TxIndex, b"tx1").expect("get tx"), None);
    assert_eq!(
        reopened.get(Column::Utxo, b"utxo1").expect("get utxo"),
        Some(b"val1".to_vec())
    );
    drop(reopened);

    let _ = std::fs::remove_dir_all(&dir);
}
