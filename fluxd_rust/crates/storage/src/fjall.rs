use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode, Readable, Snapshot};

use crate::{Column, KeyValueStore, PrefixVisitor, ReadSnapshot, StoreError, WriteBatch, WriteOp};

const SLOW_COMMIT_THRESHOLD: Duration = Duration::from_millis(500);
const SLOW_COMMIT_LOG_INTERVAL_SECS: u64 = 30;
const MIN_JOURNAL_SIZE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_HOT_MEMTABLE_BYTES: u64 = 64 * 1024 * 1024;
const MEDIUM_MEMTABLE_CAP_BYTES: u64 = 8 * 1024 * 1024;
const COLD_MEMTABLE_CAP_BYTES: u64 = 2 * 1024 * 1024;

static LAST_SLOW_COMMIT_LOG_SECS: AtomicU64 = AtomicU64::new(0);

pub struct FjallStore {
    db: Database,
    keyspaces: Arc<Vec<Keyspace>>,
    max_write_buffer_bytes: Option<u64>,
    max_journal_bytes: Option<u64>,
    fsync_interval_ms: Option<u64>,
    last_fsync_ms: AtomicU64,
    flushes_completed: AtomicU64,
}

struct FjallSnapshot {
    snapshot: Snapshot,
    keyspaces: Arc<Vec<Keyspace>>,
}

impl FjallSnapshot {
    fn keyspace(&self, column: Column) -> Result<&Keyspace, StoreError> {
        self.keyspaces
            .get(column.index())
            .ok_or_else(|| StoreError::Backend(format!("missing keyspace {}", column.as_str())))
    }
}

impl ReadSnapshot for FjallSnapshot {
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let ks = self.keyspace(column)?;
        let value = self.snapshot.get(ks, key).map_err(map_err)?;
        Ok(value.map(|bytes| bytes.to_vec()))
    }

    fn scan_prefix(
        &self,
        column: Column,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let ks = self.keyspace(column)?;
        let mut results = Vec::new();
        for guard in self.snapshot.prefix(ks, prefix) {
            let (key, value) = guard.into_inner().map_err(map_err)?;
            results.push((key.to_vec(), value.to_vec()));
        }
        Ok(results)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        let ks = self.keyspace(column)?;
        for guard in self.snapshot.prefix(ks, prefix) {
            let (key, value) = guard.into_inner().map_err(map_err)?;
            visitor(key.as_ref(), value.as_ref())?;
        }
        Ok(())
    }

    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        let ks = self.keyspace(column)?;
        match self.snapshot.prefix(ks, prefix).next() {
            Some(guard) => {
                let _ = guard.key().map_err(map_err)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FjallTelemetrySnapshot {
    pub write_buffer_bytes: u64,
    pub max_write_buffer_bytes: Option<u64>,
    pub journal_count: u64,
    pub journal_disk_space_bytes: u64,
    pub max_journal_bytes: Option<u64>,
    pub flushes_completed: u64,
    pub active_compactions: u64,
    pub compactions_completed: u64,
    pub time_compacting_us: u64,
    pub utxo_segments: u64,
    pub utxo_flushes_completed: u64,
    pub tx_index_segments: u64,
    pub tx_index_flushes_completed: u64,
    pub spent_index_segments: u64,
    pub spent_index_flushes_completed: u64,
    pub address_outpoint_segments: u64,
    pub address_outpoint_flushes_completed: u64,
    pub address_delta_segments: u64,
    pub address_delta_flushes_completed: u64,
    pub header_index_segments: u64,
    pub header_index_flushes_completed: u64,
}

#[derive(Clone, Debug, Default)]
pub struct FjallOptions {
    pub cache_bytes: Option<u64>,
    pub write_buffer_bytes: Option<u64>,
    pub journal_bytes: Option<u64>,
    pub memtable_bytes: Option<u32>,
    pub flush_workers: Option<usize>,
    pub compaction_workers: Option<usize>,
    pub fsync_ms: Option<u16>,
    pub reset_columns: Vec<Column>,
}

impl FjallOptions {
    /// Returns the per-keyspace memtable size budget for `column`.
    ///
    /// High-volume IBD/index columns use the full configured memtable budget
    /// (default 64 MiB), medium metadata/index columns cap at 8 MiB, and tiny/cold
    /// columns cap at 2 MiB to keep worst-case write buffer and WAL retention small.
    pub fn memtable_size_for_column(&self, column: Column) -> u64 {
        let base = self
            .memtable_bytes
            .map(u64::from)
            .unwrap_or(DEFAULT_HOT_MEMTABLE_BYTES);
        match column {
            Column::Utxo
            | Column::TxIndex
            | Column::SpentIndex
            | Column::AddressOutpoint
            | Column::AddressDelta
            | Column::BlockHeader
            | Column::BlockUndo => base,
            Column::BlockIndex
            | Column::HeaderIndex
            | Column::HeightIndex
            | Column::TimestampIndex
            | Column::BlockTimestamp
            | Column::NullifierSprout
            | Column::NullifierSapling => base.min(MEDIUM_MEMTABLE_CAP_BYTES),
            Column::Meta
            | Column::AnchorSprout
            | Column::AnchorSapling
            | Column::Fluxnode
            | Column::FluxnodeKey
            | Column::FluxnodeDelegates
            | Column::UnconnectedBlock => base.min(COLD_MEMTABLE_CAP_BYTES),
        }
    }

    /// Total configured memtable capacity summed across all columns.
    pub fn total_memtable_budget_bytes(&self) -> u64 {
        Column::ALL
            .iter()
            .map(|&column| self.memtable_size_for_column(column))
            .fold(0u64, u64::saturating_add)
    }

    fn keyspace_options(&self, column: Column) -> KeyspaceCreateOptions {
        KeyspaceCreateOptions::default().max_memtable_size(self.memtable_size_for_column(column))
    }
}

impl FjallStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_options(path, FjallOptions::default())
    }

    pub fn open_with_options(
        path: impl AsRef<Path>,
        options: FjallOptions,
    ) -> Result<Self, StoreError> {
        let mut builder = Database::builder(path);
        if let Some(bytes) = options.cache_bytes {
            builder = builder.cache_size(bytes);
        }
        if let Some(bytes) = options.journal_bytes {
            builder = builder.max_journaling_size(bytes.max(MIN_JOURNAL_SIZE_BYTES));
        }
        let workers = match (options.flush_workers, options.compaction_workers) {
            (Some(f), Some(c)) => Some(f.saturating_add(c).max(1)),
            (Some(f), None) => Some(f.max(1)),
            (None, Some(c)) => Some(c.max(1)),
            (None, None) => None,
        };
        if let Some(workers) = workers {
            builder = builder.worker_threads(workers);
        }

        let db = builder.open().map_err(map_err)?;
        let mut keyspaces = Vec::with_capacity(Column::ALL.len());
        for column in Column::ALL {
            if options.reset_columns.contains(&column) && db.keyspace_exists(column.as_str()) {
                let existing = db
                    .keyspace(column.as_str(), KeyspaceCreateOptions::default)
                    .map_err(map_err)?;
                db.delete_keyspace(existing).map_err(map_err)?;
            }
            let ks_opts = options.keyspace_options(column);
            let handle = db
                .keyspace(column.as_str(), move || ks_opts)
                .map_err(map_err)?;
            keyspaces.push(handle);
        }

        Ok(Self {
            db,
            keyspaces: Arc::new(keyspaces),
            max_write_buffer_bytes: options.write_buffer_bytes,
            max_journal_bytes: options.journal_bytes,
            fsync_interval_ms: options.fsync_ms.map(u64::from),
            last_fsync_ms: AtomicU64::new(now_millis()),
            flushes_completed: AtomicU64::new(0),
        })
    }

    fn keyspace(&self, column: Column) -> Result<&Keyspace, StoreError> {
        self.keyspaces
            .get(column.index())
            .ok_or_else(|| StoreError::Backend(format!("missing keyspace {}", column.as_str())))
    }

    pub fn telemetry_snapshot(&self) -> FjallTelemetrySnapshot {
        let (utxo_segments, utxo_flushes_completed) = self.keyspace_telemetry(Column::Utxo);
        let (tx_index_segments, tx_index_flushes_completed) =
            self.keyspace_telemetry(Column::TxIndex);
        let (spent_index_segments, spent_index_flushes_completed) =
            self.keyspace_telemetry(Column::SpentIndex);
        let (address_outpoint_segments, address_outpoint_flushes_completed) =
            self.keyspace_telemetry(Column::AddressOutpoint);
        let (address_delta_segments, address_delta_flushes_completed) =
            self.keyspace_telemetry(Column::AddressDelta);
        let (header_index_segments, header_index_flushes_completed) =
            self.keyspace_telemetry(Column::HeaderIndex);

        FjallTelemetrySnapshot {
            write_buffer_bytes: self.db.write_buffer_size(),
            max_write_buffer_bytes: self.max_write_buffer_bytes,
            journal_count: self.db.journal_count() as u64,
            journal_disk_space_bytes: self.db.journal_disk_space().unwrap_or(0),
            max_journal_bytes: self.max_journal_bytes,
            flushes_completed: self.flushes_completed.load(Ordering::Relaxed),
            active_compactions: self.db.active_compactions() as u64,
            compactions_completed: self.db.compactions_completed() as u64,
            time_compacting_us: self.db.time_compacting().as_micros() as u64,
            utxo_segments,
            utxo_flushes_completed,
            tx_index_segments,
            tx_index_flushes_completed,
            spent_index_segments,
            spent_index_flushes_completed,
            address_outpoint_segments,
            address_outpoint_flushes_completed,
            address_delta_segments,
            address_delta_flushes_completed,
            header_index_segments,
            header_index_flushes_completed,
        }
    }

    fn keyspace_telemetry(&self, column: Column) -> (u64, u64) {
        match self.keyspace(column) {
            Ok(ks) => (ks.table_count() as u64, ks.sealed_memtable_count() as u64),
            Err(_) => (0, 0),
        }
    }

    pub fn column_disk_space(&self, column: Column) -> u64 {
        self.keyspace(column).map(|ks| ks.disk_space()).unwrap_or(0)
    }
}

impl KeyValueStore for FjallStore {
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let ks = self.keyspace(column)?;
        let value = ks.get(key).map_err(map_err)?;
        Ok(value.map(|bytes| bytes.to_vec()))
    }

    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let ks = self.keyspace(column)?;
        ks.insert(key, value).map_err(map_err)?;
        Ok(())
    }

    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
        let ks = self.keyspace(column)?;
        ks.remove(key).map_err(map_err)?;
        Ok(())
    }

    fn scan_prefix(
        &self,
        column: Column,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let ks = self.keyspace(column)?;
        let mut results = Vec::new();
        for guard in ks.prefix(prefix) {
            let (key, value) = guard.into_inner().map_err(map_err)?;
            results.push((key.to_vec(), value.to_vec()));
        }
        Ok(results)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        let ks = self.keyspace(column)?;
        for guard in ks.prefix(prefix) {
            let (key, value) = guard.into_inner().map_err(map_err)?;
            visitor(key.as_ref(), value.as_ref())?;
        }
        Ok(())
    }

    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        let ks = self.keyspace(column)?;
        match ks.prefix(prefix).next() {
            Some(guard) => {
                let _ = guard.key().map_err(map_err)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn snapshot(&self) -> Box<dyn ReadSnapshot> {
        Box::new(FjallSnapshot {
            snapshot: self.db.snapshot(),
            keyspaces: Arc::clone(&self.keyspaces),
        })
    }

    fn sync(&self) -> Result<(), StoreError> {
        self.db.persist(PersistMode::SyncData).map_err(map_err)?;
        self.last_fsync_ms.store(now_millis(), Ordering::Relaxed);
        self.flushes_completed.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        if batch.is_empty() {
            return Ok(());
        }

        let mut sync_now_ms = None;
        let mut persist_mode = PersistMode::Buffer;
        if let Some(interval_ms) = self.fsync_interval_ms {
            let now = now_millis();
            let last = self.last_fsync_ms.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= interval_ms {
                persist_mode = PersistMode::SyncData;
                sync_now_ms = Some(now);
            }
        }

        let mut fjall_batch = self.db.batch().durability(Some(persist_mode));
        for op in batch.iter() {
            match op {
                WriteOp::Put { column, key, value } => {
                    let ks = self.keyspace(*column)?;
                    fjall_batch.insert(ks, key.as_slice(), value.as_slice());
                }
                WriteOp::Delete { column, key } => {
                    let ks = self.keyspace(*column)?;
                    fjall_batch.remove(ks, key.as_slice());
                }
            }
        }
        let commit_start = Instant::now();
        fjall_batch.commit().map_err(map_err)?;
        if let Some(now) = sync_now_ms {
            self.last_fsync_ms.store(now, Ordering::Relaxed);
            self.flushes_completed.fetch_add(1, Ordering::Relaxed);
        }
        let elapsed = commit_start.elapsed();
        if elapsed >= SLOW_COMMIT_THRESHOLD {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let last = LAST_SLOW_COMMIT_LOG_SECS.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= SLOW_COMMIT_LOG_INTERVAL_SECS
                && LAST_SLOW_COMMIT_LOG_SECS
                    .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                fluxd_log::log_warn!(
                    "Warning: Fjall write_batch commit took {}ms (ops {}, write_buffer {}B, journals {}, active_compactions {})",
                    elapsed.as_millis(),
                    batch.len(),
                    self.db.write_buffer_size(),
                    self.db.journal_count(),
                    self.db.active_compactions(),
                );
            }
        }
        Ok(())
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn map_err(err: fjall::Error) -> StoreError {
    StoreError::Backend(err.to_string())
}
