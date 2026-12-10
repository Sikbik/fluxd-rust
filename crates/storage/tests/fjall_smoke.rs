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
    assert!(store
        .has_prefix(Column::Meta, b"prefix:")
        .expect("has_prefix"));
    assert!(!store
        .has_prefix(Column::Meta, b"missing:")
        .expect("has_prefix"));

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
    assert_eq!(snap.get(Column::Utxo, b"utxo1").expect("snap utxo"), None);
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
    assert_eq!(
        opts.memtable_size_for_column(Column::Utxo),
        64 * 1024 * 1024
    );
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
        store
            .put(Column::Utxo, b"utxo1", b"val1")
            .expect("put utxo");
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

#[test]
fn fjall_survives_sigkill_without_torn_batches() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const CHILD_ENV: &str = "FLUXD_FJALL_KILL9_CHILD_DIR";
    if let Ok(child_dir) = std::env::var(CHILD_ENV) {
        let store = FjallStore::open(&child_dir).expect("child open");
        for i in 0u32..100 {
            let mut batch = WriteBatch::new();
            let k = i.to_be_bytes();
            let v = format!("block_{i}").into_bytes();
            batch.put(Column::Meta, k, v.clone());
            batch.put(Column::Utxo, k, v.clone());
            batch.put(Column::Fluxnode, k, v);
            store.write_batch(&batch).expect("child write_batch");
            if i == 49 {
                store.sync().expect("child sync");
            }
        }
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "READY").expect("write ready");
        stdout.flush().expect("flush ready");
        // Block until parent sends SIGKILL; never drops FjallStore cleanly.
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    let mut dir = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    dir.push(format!("fluxd_fjall_kill9_{}_{nanos}", std::process::id()));

    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg("fjall_survives_sigkill_without_torn_batches")
        .arg("--nocapture")
        .env(CHILD_ENV, &dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn child");

    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut saw_ready = false;
    while reader.read_line(&mut line).expect("read child line") > 0 {
        if line.trim() == "READY" {
            saw_ready = true;
            break;
        }
        line.clear();
    }
    assert!(saw_ready, "child did not reach READY state");

    // Abruptly terminate the child process (SIGKILL on Unix) without clean drop.
    child.kill().expect("kill child");
    let _ = child.wait();

    // Reopen and verify all 100 multi-column batches survived intact.
    let reopened = FjallStore::open(&dir).expect("reopen after sigkill");
    for i in 0u32..100 {
        let k = i.to_be_bytes();
        let expected = format!("block_{i}").into_bytes();
        assert_eq!(
            reopened.get(Column::Meta, &k).expect("meta"),
            Some(expected.clone()),
            "missing Meta key {i}"
        );
        assert_eq!(
            reopened.get(Column::Utxo, &k).expect("utxo"),
            Some(expected.clone()),
            "missing Utxo key {i}"
        );
        assert_eq!(
            reopened.get(Column::Fluxnode, &k).expect("fluxnode"),
            Some(expected),
            "missing Fluxnode key {i}"
        );
    }

    // Verify the recovered store remains healthy for subsequent writes.
    reopened
        .put(Column::Meta, b"post_crash", b"healthy")
        .expect("post-crash write");
    reopened.sync().expect("post-crash sync");
    drop(reopened);

    let reopened2 = FjallStore::open(&dir).expect("reopen2");
    assert_eq!(
        reopened2
            .get(Column::Meta, b"post_crash")
            .expect("post_crash"),
        Some(b"healthy".to_vec())
    );
    drop(reopened2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fjall_options_and_sealed_memtables_telemetry() {
    let mut dir = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    dir.push(format!("fluxd_fjall_opts_{}_{nanos}", std::process::id()));

    // Values below Fjall's minimum thresholds (1 MiB write buffer, 64 MiB journal)
    // must clamp cleanly without panicking.
    let opts = fluxd_storage::fjall::FjallOptions {
        cache_bytes: Some(8 * 1024 * 1024),
        write_buffer_bytes: Some(128 * 1024),
        journal_bytes: Some(16 * 1024 * 1024),
        memtable_bytes: Some(4 * 1024 * 1024),
        flush_workers: Some(1),
        compaction_workers: Some(1),
        fsync_ms: Some(1_000),
        reset_columns: Vec::new(),
    };
    let store = FjallStore::open_with_options(&dir, opts).expect("open with options");
    let snap = store.telemetry_snapshot();
    assert_eq!(snap.max_write_buffer_bytes, Some(1024 * 1024));
    assert_eq!(snap.max_journal_bytes, Some(64 * 1024 * 1024));
    assert_eq!(snap.flushes_completed, 0);
    assert_eq!(snap.utxo_sealed_memtables, 0);
    assert_eq!(snap.tx_index_sealed_memtables, 0);
    assert_eq!(snap.spent_index_sealed_memtables, 0);
    assert_eq!(snap.address_outpoint_sealed_memtables, 0);
    assert_eq!(snap.address_delta_sealed_memtables, 0);
    assert_eq!(snap.header_index_sealed_memtables, 0);

    // Write ~1.5 MiB split across 3 columns (~512 KiB each, each below the 1 MiB per-keyspace cap).
    // Global write_buffer_bytes enforcement must rotate and flush at least one keyspace to disk.
    let payload = vec![0x5au8; 4096];
    for round in 0u32..128 {
        let mut batch = WriteBatch::new();
        let key = round.to_be_bytes();
        batch.put(Column::Utxo, key, payload.clone());
        batch.put(Column::TxIndex, key, payload.clone());
        batch.put(Column::SpentIndex, key, payload.clone());
        store.write_batch(&batch).expect("write batch");
    }

    let mut saw_flushed_segment = false;
    for _ in 0..100 {
        let snap = store.telemetry_snapshot();
        if snap.utxo_segments + snap.tx_index_segments + snap.spent_index_segments > 0 {
            saw_flushed_segment = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        saw_flushed_segment,
        "expected global write_buffer_bytes cap to rotate and flush at least one keyspace"
    );

    store.sync().expect("sync");
    let synced = store.telemetry_snapshot();
    assert!(synced.flushes_completed >= 1);
    let _ = (
        synced.utxo_sealed_memtables,
        synced.tx_index_sealed_memtables,
        synced.spent_index_sealed_memtables,
        synced.address_outpoint_sealed_memtables,
        synced.address_delta_sealed_memtables,
        synced.header_index_sealed_memtables,
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fjall_block_filter_columns_roundtrip_durability_and_cold_budget() {
    let opts = fluxd_storage::fjall::FjallOptions {
        memtable_bytes: Some(64 * 1024 * 1024),
        ..Default::default()
    };
    assert_eq!(
        opts.memtable_size_for_column(Column::BlockFilter),
        2 * 1024 * 1024
    );
    assert_eq!(
        opts.memtable_size_for_column(Column::BlockFilterHeader),
        2 * 1024 * 1024
    );

    let mut dir = std::env::temp_dir();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    dir.push(format!("fluxd_fjall_bf_{}_{nanos}", std::process::id()));

    let block_hash_a = [0x11u8; 32];
    let block_hash_b = [0x22u8; 32];
    let filter_a = vec![0x02, 0xde, 0xad, 0xbe, 0xef];
    let header_a = [0x33u8; 64];
    let filter_b = vec![0x01, 0xca, 0xfe];
    let header_b = [0x44u8; 64];

    {
        let store = FjallStore::open(&dir).expect("open");
        let mut batch = WriteBatch::new();
        batch.put(Column::BlockFilter, block_hash_a, filter_a.clone());
        batch.put(Column::BlockFilterHeader, block_hash_a, header_a);
        batch.put(Column::BlockFilter, block_hash_b, filter_b.clone());
        batch.put(Column::BlockFilterHeader, block_hash_b, header_b);
        store.write_batch(&batch).expect("write filter batch");

        let mut rollback = WriteBatch::new();
        rollback.delete(Column::BlockFilter, block_hash_b);
        rollback.delete(Column::BlockFilterHeader, block_hash_b);
        store.write_batch(&rollback).expect("rollback block_b");
        store.sync().expect("sync");
    }

    {
        let reopened = FjallStore::open(&dir).expect("reopen");
        assert_eq!(
            reopened
                .get(Column::BlockFilter, &block_hash_a)
                .expect("get filter a"),
            Some(filter_a)
        );
        assert_eq!(
            reopened
                .get(Column::BlockFilterHeader, &block_hash_a)
                .expect("get header a"),
            Some(header_a.to_vec())
        );
        assert_eq!(
            reopened
                .get(Column::BlockFilter, &block_hash_b)
                .expect("get filter b"),
            None
        );
        assert_eq!(
            reopened
                .get(Column::BlockFilterHeader, &block_hash_b)
                .expect("get header b"),
            None
        );
    }

    // Selective reset must wipe only the requested filter columns.
    let reset_opts = fluxd_storage::fjall::FjallOptions {
        reset_columns: vec![Column::BlockFilter, Column::BlockFilterHeader],
        ..Default::default()
    };
    let reset = FjallStore::open_with_options(&dir, reset_opts).expect("reopen with reset");
    assert_eq!(
        reset
            .get(Column::BlockFilter, &block_hash_a)
            .expect("after reset filter"),
        None
    );
    assert_eq!(
        reset
            .get(Column::BlockFilterHeader, &block_hash_a)
            .expect("after reset header"),
        None
    );
    drop(reset);

    let _ = std::fs::remove_dir_all(&dir);
}
