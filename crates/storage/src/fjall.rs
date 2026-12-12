use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fjall::{
    config::PinningPolicy, AbstractTree, Database, Keyspace, KeyspaceCreateOptions, PersistMode,
    Readable, Snapshot,
};

use crate::{Column, KeyValueStore, PrefixVisitor, ReadSnapshot, StoreError, WriteBatch, WriteOp};

const SLOW_COMMIT_THRESHOLD: Duration = Duration::from_millis(500);
const SLOW_COMMIT_LOG_INTERVAL_SECS: u64 = 30;
const MIN_JOURNAL_SIZE_BYTES: u64 = 64 * 1024 * 1024;
const MIN_WRITE_BUFFER_BYTES: u64 = 1024 * 1024;
const WRITE_BUFFER_ROTATE_INTERVAL_MS: u64 = 50;
const QUIET_TIP_MEMTABLE_BYTES: u64 = 16 * 1024 * 1024;
const QUIET_TIP_MAX_ROTATIONS: usize = 4;
const QUIET_TIP_BULK_MIN_BYTES: u64 = 1024 * 1024;
const DEFAULT_HOT_MEMTABLE_BYTES: u64 = 64 * 1024 * 1024;
const MEDIUM_MEMTABLE_CAP_BYTES: u64 = 8 * 1024 * 1024;
const COLD_MEMTABLE_CAP_BYTES: u64 = 2 * 1024 * 1024;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const DEFAULT_MAX_CACHED_FILES: usize = 512;
#[cfg(target_os = "windows")]
const DEFAULT_MAX_CACHED_FILES: usize = 400;
#[cfg(target_os = "macos")]
const DEFAULT_MAX_CACHED_FILES: usize = 150;

static LAST_SLOW_COMMIT_LOG_SECS: AtomicU64 = AtomicU64::new(0);

pub struct FjallStore {
    db: Database,
    keyspaces: Arc<Vec<Keyspace>>,
    column_written_bytes: Vec<AtomicU64>,
    column_memtable_bytes: Vec<u64>,
    max_write_buffer_bytes: Option<u64>,
    max_journal_bytes: Option<u64>,
    fsync_interval_ms: Option<u64>,
    last_fsync_ms: AtomicU64,
    started_at: Instant,
    last_wb_rotate_elapsed_ms: AtomicU64,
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

/// Progress of one idle poll. A rotation merely queues work. The allocator
/// can reclaim memory only after the last worker has released its tables.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdleMemtableTrim {
    Deferred,
    Rotated(usize),
    Idle,
}

#[derive(Clone, Debug, Default)]
pub struct FjallTelemetrySnapshot {
    pub block_cache_bytes: u64,
    pub block_cache_capacity_bytes: u64,
    pub pinned_filter_bytes: u64,
    pub pinned_index_bytes: u64,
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
    pub utxo_sealed_memtables: u64,
    pub tx_index_segments: u64,
    pub tx_index_sealed_memtables: u64,
    pub spent_index_segments: u64,
    pub spent_index_sealed_memtables: u64,
    pub address_outpoint_segments: u64,
    pub address_outpoint_sealed_memtables: u64,
    pub address_delta_segments: u64,
    pub address_delta_sealed_memtables: u64,
    pub header_index_segments: u64,
    pub header_index_sealed_memtables: u64,
    pub height_index_segments: u64,
    pub height_index_sealed_memtables: u64,
}

#[derive(Clone, Debug)]
pub struct FjallOptions {
    pub cache_bytes: Option<u64>,
    pub write_buffer_bytes: Option<u64>,
    pub journal_bytes: Option<u64>,
    pub memtable_bytes: Option<u32>,
    pub flush_workers: Option<usize>,
    pub compaction_workers: Option<usize>,
    /// Sync every published batch by default. Positive intervals coalesce
    /// journal syncs across commits, and None opts out of automatic syncs.
    pub fsync_ms: Option<u16>,
    pub reset_columns: Vec<Column>,
}

impl Default for FjallOptions {
    fn default() -> Self {
        Self {
            cache_bytes: None,
            write_buffer_bytes: None,
            journal_bytes: None,
            memtable_bytes: None,
            flush_workers: None,
            compaction_workers: None,
            fsync_ms: Some(0),
            reset_columns: Vec::new(),
        }
    }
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
            | Column::UnconnectedBlock
            | Column::BlockFilter
            | Column::BlockFilterHeader => base.min(COLD_MEMTABLE_CAP_BYTES),
        }
    }

    /// Total configured memtable capacity summed across all columns.
    pub fn total_memtable_budget_bytes(&self) -> u64 {
        Column::ALL
            .iter()
            .map(|&column| self.memtable_size_for_column(column))
            .fold(0u64, u64::saturating_add)
    }

    fn effective_memtable_size(&self, column: Column) -> u64 {
        let mut memtable_size = self.memtable_size_for_column(column);
        if let Some(write_buffer_bytes) = self.write_buffer_bytes {
            memtable_size = memtable_size.min(write_buffer_bytes.max(MIN_WRITE_BUFFER_BYTES));
        }
        memtable_size
    }

    fn keyspace_options(&self, column: Column) -> KeyspaceCreateOptions {
        let options = KeyspaceCreateOptions::default()
            .max_memtable_size(self.effective_memtable_size(column));
        if matches!(
            column,
            Column::Utxo | Column::HeaderIndex | Column::HeightIndex
        ) {
            // A full filter or index can exceed one cache shard and be reread on
            // each lookup. Pin full blocks for the three hot lookup paths. Deeper
            // levels still use Fjall's partitioning policy and cache small pieces.
            // Existing keyspaces retain their original policy.
            options
                .filter_block_pinning_policy(PinningPolicy::all(true))
                .index_block_pinning_policy(PinningPolicy::all(true))
        } else {
            options
        }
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
        let clamped_write_buffer = options
            .write_buffer_bytes
            .map(|bytes| bytes.max(MIN_WRITE_BUFFER_BYTES));
        let clamped_journal = options
            .journal_bytes
            .map(|bytes| bytes.max(MIN_JOURNAL_SIZE_BYTES));

        let mut builder = Database::builder(path).max_cached_files(Some(DEFAULT_MAX_CACHED_FILES));
        if let Some(bytes) = options.cache_bytes {
            builder = builder.cache_size(bytes);
        }
        if let Some(bytes) = clamped_write_buffer {
            // Fjall 3.1 marks `max_write_buffer_size` as `#[deprecated = "todo"]` and stores it on
            // `Config` without enforcing it yet; wire it for forward compatibility and also enforce
            // the global write-buffer budget explicitly in `FjallStore`.
            #[allow(deprecated)]
            {
                builder = builder.max_write_buffer_size(Some(bytes));
            }
        }
        if let Some(bytes) = clamped_journal {
            builder = builder.max_journaling_size(bytes);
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
        let mut column_memtable_bytes = Vec::with_capacity(Column::ALL.len());
        for column in Column::ALL {
            if options.reset_columns.contains(&column) && db.keyspace_exists(column.as_str()) {
                let existing = db
                    .keyspace(column.as_str(), KeyspaceCreateOptions::default)
                    .map_err(map_err)?;
                db.delete_keyspace(existing).map_err(map_err)?;
            }
            let effective_memtable = options.effective_memtable_size(column);
            let ks_opts = options.keyspace_options(column);
            let handle = db
                .keyspace(column.as_str(), move || ks_opts)
                .map_err(map_err)?;
            keyspaces.push(handle);
            column_memtable_bytes.push(effective_memtable);
        }

        Ok(Self {
            db,
            keyspaces: Arc::new(keyspaces),
            column_written_bytes: (0..Column::ALL.len()).map(|_| AtomicU64::new(0)).collect(),
            column_memtable_bytes,
            max_write_buffer_bytes: clamped_write_buffer,
            max_journal_bytes: clamped_journal,
            fsync_interval_ms: options.fsync_ms.map(u64::from),
            last_fsync_ms: AtomicU64::new(0),
            started_at: Instant::now(),
            last_wb_rotate_elapsed_ms: AtomicU64::new(0),
            flushes_completed: AtomicU64::new(0),
        })
    }

    fn keyspace(&self, column: Column) -> Result<&Keyspace, StoreError> {
        self.keyspaces
            .get(column.index())
            .ok_or_else(|| StoreError::Backend(format!("missing keyspace {}", column.as_str())))
    }

    fn note_column_written_index(&self, idx: usize, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let Some(counter) = self.column_written_bytes.get(idx) else {
            return;
        };
        let cap = self.column_memtable_bytes.get(idx).copied().unwrap_or(0);
        if cap == 0 {
            counter.fetch_add(bytes, Ordering::Relaxed);
            return;
        }
        let mut cur = counter.load(Ordering::Relaxed);
        loop {
            let next = cur.saturating_add(bytes);
            let wrapped = if next >= cap { next % cap } else { next };
            match counter.compare_exchange_weak(cur, wrapped, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    fn enforce_write_buffer_budget(&self) -> Result<(), StoreError> {
        let Some(limit) = self.max_write_buffer_bytes else {
            return Ok(());
        };
        if self.db.write_buffer_size() <= limit {
            return Ok(());
        }
        let elapsed_ms = (self.started_at.elapsed().as_millis() as u64).saturating_add(1);
        self.rotate_over_budget_at(elapsed_ms)
    }

    fn rotate_over_budget_at(&self, elapsed_ms: u64) -> Result<(), StoreError> {
        let last = self.last_wb_rotate_elapsed_ms.load(Ordering::Relaxed);
        if last != 0 && elapsed_ms.saturating_sub(last) < WRITE_BUFFER_ROTATE_INTERVAL_MS {
            return Ok(());
        }

        let mut best_idx = None;
        let mut best_bytes = 0u64;
        for (idx, counter) in self.column_written_bytes.iter().enumerate() {
            let written = counter.load(Ordering::Relaxed);
            if written == 0 || written <= best_bytes {
                continue;
            }
            if let Some(ks) = self.keyspaces.get(idx) {
                if ks.sealed_memtable_count() < 2 {
                    best_idx = Some(idx);
                    best_bytes = written;
                }
            }
        }
        let Some(idx) = best_idx else {
            return Ok(());
        };
        if self
            .last_wb_rotate_elapsed_ms
            .compare_exchange(last, elapsed_ms, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return Ok(());
        }
        self.column_written_bytes[idx].store(0, Ordering::Relaxed);
        if let Some(ks) = self.keyspaces.get(idx) {
            ks.rotate_memtable().map_err(map_err)?;
        }
        Ok(())
    }

    /// Called only under the clean overlay's read lock. Each call queues a
    /// limited amount of work for Fjall's workers and never waits for a flush.
    pub(crate) fn trim_idle_memtables(&self) -> Result<IdleMemtableTrim, StoreError> {
        if self
            .keyspaces
            .iter()
            .any(|ks| ks.sealed_memtable_count() != 0)
            || self.db.supervisor.snapshot_tracker.open_snapshots() != 0
        {
            return Ok(IdleMemtableTrim::Deferred);
        }
        if self.db.write_buffer_size() == 0 {
            return Ok(IdleMemtableTrim::Idle);
        }
        // Fjall 3.1 subtracts flushed bytes from the write buffer even when
        // old versions still retain the sealed memtables. The history sum can
        // count a shared table more than once, so use it only as a hint.
        let retained = self.estimated_memtable_bytes();
        if retained <= QUIET_TIP_MEMTABLE_BYTES {
            return Ok(IdleMemtableTrim::Idle);
        }

        let mut candidates: Vec<_> = self
            .keyspaces
            .iter()
            .enumerate()
            .map(|(idx, ks)| (ks.tree.active_memtable().size(), idx))
            .filter(|&(bytes, _)| bytes > 0)
            .collect();
        candidates.sort_unstable_by_key(|&(bytes, _)| std::cmp::Reverse(bytes));
        // Rotation runs version GC before its own flush has finished. GC
        // keeps the newest version below the snapshot watermark, which can
        // lag the last flush by one sequence number. Reserve up to two small
        // tables for later polls to advance it. Never synthesize writes.
        let count = candidates
            .len()
            .saturating_sub(2)
            .clamp(1, QUIET_TIP_MAX_ROTATIONS);
        let mut rotated = 0;
        for (bytes, idx) in candidates.into_iter().take(count) {
            if rotated > 0 && bytes < QUIET_TIP_BULK_MIN_BYTES {
                break;
            }
            if self.keyspaces[idx].rotate_memtable().map_err(map_err)? {
                self.column_written_bytes[idx].store(0, Ordering::Relaxed);
                rotated += 1;
            }
        }
        fluxd_log::log_debug!(
            "Quiet tip rotated {rotated} Fjall memtables (estimated {retained} B before rotation, block cache {} of {} B)",
            self.db.cache_size(),
            self.db.cache_capacity()
        );
        Ok(if rotated == 0 {
            IdleMemtableTrim::Idle
        } else {
            IdleMemtableTrim::Rotated(rotated)
        })
    }

    fn estimated_memtable_bytes(&self) -> u64 {
        self.keyspaces.iter().fold(0u64, |sum, ks| {
            sum.saturating_add(ks.tree.version_memtable_size_sum())
        })
    }

    pub fn telemetry_snapshot(&self) -> FjallTelemetrySnapshot {
        let (utxo_segments, utxo_sealed_memtables) = self.keyspace_telemetry(Column::Utxo);
        let (tx_index_segments, tx_index_sealed_memtables) =
            self.keyspace_telemetry(Column::TxIndex);
        let (spent_index_segments, spent_index_sealed_memtables) =
            self.keyspace_telemetry(Column::SpentIndex);
        let (address_outpoint_segments, address_outpoint_sealed_memtables) =
            self.keyspace_telemetry(Column::AddressOutpoint);
        let (address_delta_segments, address_delta_sealed_memtables) =
            self.keyspace_telemetry(Column::AddressDelta);
        let (header_index_segments, header_index_sealed_memtables) =
            self.keyspace_telemetry(Column::HeaderIndex);

        let (height_index_segments, height_index_sealed_memtables) =
            self.keyspace_telemetry(Column::HeightIndex);
        // These are current table metadata sizes. Reading the counters does
        // not load data blocks, and only happens when telemetry is requested.
        let (pinned_filter_bytes, pinned_index_bytes) =
            self.keyspaces
                .iter()
                .fold((0u64, 0u64), |(filters, indexes), ks| {
                    (
                        filters.saturating_add(ks.tree.pinned_filter_size() as u64),
                        indexes.saturating_add(ks.tree.pinned_block_index_size() as u64),
                    )
                });

        FjallTelemetrySnapshot {
            pinned_filter_bytes,
            pinned_index_bytes,
            block_cache_bytes: self.db.cache_size(),
            block_cache_capacity_bytes: self.db.cache_capacity(),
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
            utxo_sealed_memtables,
            tx_index_segments,
            tx_index_sealed_memtables,
            spent_index_segments,
            spent_index_sealed_memtables,
            address_outpoint_segments,
            address_outpoint_sealed_memtables,
            address_delta_segments,
            address_delta_sealed_memtables,
            header_index_segments,
            header_index_sealed_memtables,
            height_index_segments,
            height_index_sealed_memtables,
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
    fn batch_is_durable(&self) -> bool {
        self.fsync_interval_ms == Some(0)
    }

    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let ks = self.keyspace(column)?;
        let value = ks.get(key).map_err(map_err)?;
        Ok(value.map(|bytes| bytes.to_vec()))
    }

    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let mut batch = WriteBatch::new();
        batch.put(column, key, value);
        self.write_batch(&batch)
    }

    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
        let mut batch = WriteBatch::new();
        batch.delete(column, key);
        self.write_batch(&batch)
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
        self.last_fsync_ms.fetch_max(
            self.started_at.elapsed().as_millis() as u64,
            Ordering::Relaxed,
        );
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
            let now = self.started_at.elapsed().as_millis() as u64;
            let last = self.last_fsync_ms.load(Ordering::Relaxed);
            if now.saturating_sub(last) >= interval_ms {
                persist_mode = PersistMode::SyncData;
                sync_now_ms = Some(now);
            }
        }

        let mut fjall_batch = self.db.batch().durability(Some(persist_mode));
        let mut written_by_col = [0u64; Column::ALL.len()];
        for op in batch.iter() {
            match op {
                WriteOp::Put { column, key, value } => {
                    let ks = self.keyspace(*column)?;
                    let key_bytes = key.as_slice();
                    let value_bytes = value.as_slice();
                    fjall_batch.insert(ks, key_bytes, value_bytes);
                    written_by_col[column.index()] = written_by_col[column.index()]
                        .saturating_add((key_bytes.len().saturating_add(value_bytes.len())) as u64);
                }
                WriteOp::Delete { column, key } => {
                    let ks = self.keyspace(*column)?;
                    let key_bytes = key.as_slice();
                    fjall_batch.remove(ks, key_bytes);
                    written_by_col[column.index()] =
                        written_by_col[column.index()].saturating_add(key_bytes.len() as u64);
                }
            }
        }
        let commit_start = Instant::now();
        fjall_batch.commit().map_err(map_err)?;
        for (idx, bytes) in written_by_col.into_iter().enumerate() {
            if bytes > 0 {
                self.note_column_written_index(idx, bytes);
            }
        }
        self.enforce_write_buffer_budget()?;
        if let Some(now) = sync_now_ms {
            self.last_fsync_ms.fetch_max(now, Ordering::Relaxed);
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

fn map_err(err: fjall::Error) -> StoreError {
    StoreError::Backend(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(std::path::PathBuf);

    impl AsRef<Path> for TestDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_store_dir(tag: &str) -> TestDir {
        let mut dir = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        dir.push(format!("fluxd_fjall_{tag}_{}_{nanos}", std::process::id()));
        std::fs::create_dir(&dir).expect("create test directory exclusively");
        TestDir(dir)
    }

    #[test]
    fn pinning_is_specific_to_new_coin_header_and_height_keyspaces() {
        let defaults = KeyspaceCreateOptions::default();
        let options = FjallOptions::default();
        for column in Column::ALL {
            let ks = options.keyspace_options(column);
            if matches!(
                column,
                Column::Utxo | Column::HeaderIndex | Column::HeightIndex
            ) {
                assert_eq!(ks.filter_block_pinning_policy, PinningPolicy::all(true));
                assert_eq!(ks.index_block_pinning_policy, PinningPolicy::all(true));
            } else {
                assert_eq!(
                    ks.filter_block_pinning_policy,
                    defaults.filter_block_pinning_policy
                );
                assert_eq!(
                    ks.index_block_pinning_policy,
                    defaults.index_block_pinning_policy
                );
            }
            assert_eq!(ks.filter_policy, defaults.filter_policy);
            assert_eq!(ks.data_block_size_policy, defaults.data_block_size_policy);
        }
    }

    #[test]
    fn reopening_preserves_records_and_original_read_policy() {
        let columns = [Column::Utxo, Column::HeaderIndex, Column::HeightIndex];
        for legacy in [false, true] {
            let dir = temp_store_dir("lookup_pinning");
            if legacy {
                let db = Database::builder(&dir).open().unwrap();
                for column in columns {
                    let ks = db
                        .keyspace(column.as_str(), KeyspaceCreateOptions::default)
                        .unwrap();
                    ks.insert(b"first", column.as_str().as_bytes()).unwrap();
                    ks.rotate_memtable_and_wait().unwrap();
                }
                db.persist(PersistMode::SyncAll).unwrap();
            } else {
                let store = FjallStore::open(&dir).unwrap();
                for column in columns {
                    store
                        .put(column, b"first", column.as_str().as_bytes())
                        .unwrap();
                    store
                        .keyspace(column)
                        .unwrap()
                        .rotate_memtable_and_wait()
                        .unwrap();
                }
            }

            // Exercise real tables on disk, including one created after upgrading.
            // Legacy pinning depends on the table level, which compaction can change.
            for pass in 0..3 {
                let store = FjallStore::open(&dir).unwrap();
                let snapshot = store.telemetry_snapshot();
                let mut filters = 0;
                let mut indexes = 0;
                for column in columns {
                    let expected = if legacy {
                        KeyspaceCreateOptions::default()
                    } else {
                        FjallOptions::default().keyspace_options(column)
                    };
                    let ks = store.keyspace(column).unwrap();
                    assert_eq!(
                        ks.config.filter_block_pinning_policy,
                        expected.filter_block_pinning_policy
                    );
                    assert_eq!(
                        ks.config.index_block_pinning_policy,
                        expected.index_block_pinning_policy
                    );
                    assert!(ks.tree.table_count() > 0);
                    assert!(ks.tree.filter_size() > 0);
                    filters += ks.tree.pinned_filter_size() as u64;
                    indexes += ks.tree.pinned_block_index_size() as u64;
                    if column == Column::HeightIndex {
                        assert_eq!(snapshot.height_index_segments, ks.table_count() as u64);
                        assert_eq!(snapshot.height_index_sealed_memtables, 0);
                    }
                    if pass == 2 {
                        // The final level uses partitioned tables. Fjall counts
                        // the top-level block index, but no full Bloom filter.
                        assert_eq!(ks.tree.level_table_count(0), Some(0));
                        assert_eq!(ks.tree.pinned_filter_size(), 0);
                        assert!(ks.tree.pinned_block_index_size() > 0);
                    } else if !legacy {
                        assert!(ks.tree.pinned_filter_size() > 0);
                        assert!(ks.tree.pinned_block_index_size() > 0);
                    }
                    assert_eq!(
                        store.get(column, b"first").unwrap().unwrap(),
                        column.as_str().as_bytes()
                    );
                    assert_eq!(
                        store.get(column, b"next").unwrap(),
                        (pass > 0).then(|| b"later".to_vec())
                    );
                    if pass == 0 {
                        store.put(column, b"next", b"later").unwrap();
                        ks.rotate_memtable_and_wait().unwrap();
                    } else if pass == 1 {
                        // Reopen once more after rewriting tables in a lower level.
                        ks.major_compact().unwrap();
                    }
                }
                assert_eq!(snapshot.pinned_filter_bytes, filters);
                assert_eq!(snapshot.pinned_index_bytes, indexes);
            }
        }
    }

    #[test]
    fn quiet_tip_defers_to_snapshots_and_batches_then_releases_retained_versions() {
        use crate::overlay::WriteOverlayStore;

        let dir = temp_store_dir("quiet_tip");
        let opts = FjallOptions {
            cache_bytes: Some(3 << 20),
            memtable_bytes: Some(8 << 20),
            write_buffer_bytes: Some(40 << 20),
            fsync_ms: None,
            ..Default::default()
        };
        let store = WriteOverlayStore::new(FjallStore::open_with_options(&dir, opts).unwrap());
        let db = store.inner();
        store.put(Column::Meta, b"tip", b"old").unwrap();
        assert_eq!(store.trim_idle_memtables().unwrap(), IdleMemtableTrim::Idle);
        let hot = [
            Column::Utxo,
            Column::TxIndex,
            Column::SpentIndex,
            Column::BlockHeader,
        ];
        for n in 0u32..4 {
            let mut batch = WriteBatch::new();
            for col in hot {
                for i in 0..256 {
                    batch.put(col, (n * 256 + i).to_be_bytes(), [n as u8; 4096]);
                }
            }
            store.write_batch(&batch).unwrap();
        }
        store.put(Column::HeightIndex, b"height", b"hash").unwrap();
        assert!(db.db.write_buffer_size() > QUIET_TIP_MEMTABLE_BYTES);
        let snapshot = store.snapshot();
        store.put(Column::Meta, b"tip", b"new").unwrap();
        assert_eq!(
            store.trim_idle_memtables().unwrap(),
            IdleMemtableTrim::Deferred
        );
        assert_eq!(snapshot.get(Column::Meta, b"tip").unwrap().unwrap(), b"old");
        drop(snapshot);

        store.enable_buffering().unwrap();
        store.delete(Column::Utxo, &0u32.to_be_bytes()).unwrap();
        assert_eq!(
            store.trim_idle_memtables().unwrap(),
            IdleMemtableTrim::Deferred
        );
        assert!(db.get(Column::Utxo, &0u32.to_be_bytes()).unwrap().is_some());
        store.sync().unwrap();
        store.disable_if_clean().unwrap();
        assert_eq!(
            store.trim_idle_memtables().unwrap(),
            IdleMemtableTrim::Rotated(4)
        );
        assert!(hot
            .iter()
            .all(|&c| db.keyspace(c).unwrap().tree.active_memtable().is_empty()));
        let deadline = Instant::now() + Duration::from_secs(15);
        let wait = || {
            while db.db.write_buffer_size() > QUIET_TIP_MEMTABLE_BYTES
                || db
                    .keyspaces
                    .iter()
                    .any(|ks| ks.sealed_memtable_count() != 0)
            {
                assert!(Instant::now() < deadline, "worker flush timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        // Workers can advance GC between rotations. Allow both small
        // keyspaces to drive GC, stopping as soon as memory is below budget.
        for _ in 0..2 {
            wait();
            if store.trim_idle_memtables().unwrap() == IdleMemtableTrim::Idle {
                break;
            }
        }
        wait();
        assert_eq!(store.trim_idle_memtables().unwrap(), IdleMemtableTrim::Idle);
        assert!(db.estimated_memtable_bytes() <= QUIET_TIP_MEMTABLE_BYTES);
        let telemetry = db.telemetry_snapshot();
        assert_eq!(telemetry.block_cache_capacity_bytes, 3 << 20);
        assert_eq!(telemetry.block_cache_bytes, db.db.cache_size());
        assert_eq!(db.max_write_buffer_bytes, Some(40 << 20));
        assert_eq!(db.column_memtable_bytes[Column::Utxo.index()], 8 << 20);
        assert_eq!(db.telemetry_snapshot().flushes_completed, 1);
        assert!(!db.batch_is_durable());

        store.put(Column::Utxo, b"resumed", b"value").unwrap();
        store.sync().unwrap();
        drop(store);
        let reopened = FjallStore::open(&dir).unwrap();
        assert_eq!(reopened.get(Column::Meta, b"tip").unwrap().unwrap(), b"new");
        assert_eq!(
            reopened.get(Column::Utxo, &0u32.to_be_bytes()).unwrap(),
            None
        );
        assert_eq!(
            reopened.get(Column::Utxo, b"resumed").unwrap().unwrap(),
            b"value"
        );
        for col in hot {
            assert_eq!(
                reopened.get(col, &1023u32.to_be_bytes()).unwrap().unwrap(),
                vec![3; 4096]
            );
        }
        drop(reopened);
    }

    #[test]
    fn default_syncs_every_published_batch_and_respects_explicit_opt_out() {
        for (setting, expected) in [(FjallOptions::default().fsync_ms, 3), (None, 0)] {
            let dir = temp_store_dir("durability");
            let store = FjallStore::open_with_options(
                &dir,
                FjallOptions {
                    fsync_ms: setting,
                    ..Default::default()
                },
            )
            .unwrap();
            store.put(Column::Meta, b"old", b"1").unwrap();
            let mut batch = WriteBatch::new();
            batch.put(Column::Meta, b"tip", b"2");
            batch.put(Column::BlockIndex, b"hash", b"location");
            store.write_batch(&batch).unwrap();
            store.delete(Column::Meta, b"old").unwrap();
            assert_eq!(store.telemetry_snapshot().flushes_completed, expected);
            store.sync().unwrap();
            assert_eq!(store.telemetry_snapshot().flushes_completed, expected + 1);
            drop(store);
        }
    }

    #[test]
    fn column_written_bytes_wraps_at_per_column_memtable_cap() {
        let dir = temp_store_dir("wb_wrap");
        let opts = FjallOptions {
            write_buffer_bytes: Some(MIN_WRITE_BUFFER_BYTES),
            memtable_bytes: Some(4 * 1024 * 1024),
            flush_workers: Some(1),
            compaction_workers: Some(1),
            ..Default::default()
        };
        let store = FjallStore::open_with_options(&dir, opts).expect("open");
        let idx = Column::Utxo.index();
        let cap = store.column_memtable_bytes[idx];
        assert_eq!(cap, MIN_WRITE_BUFFER_BYTES);

        // Exceeding per-column cap must wrap modulo cap instead of leaving a stale inflated counter.
        store.note_column_written_index(idx, cap + 12_345);
        assert_eq!(
            store.column_written_bytes[idx].load(Ordering::Relaxed),
            12_345
        );

        store.note_column_written_index(idx, cap - 12_345);
        assert_eq!(store.column_written_bytes[idx].load(Ordering::Relaxed), 0);

        drop(store);
    }

    #[test]
    fn enforce_write_buffer_budget_rotates_small_multi_column_writes_and_rate_limits() {
        let dir = temp_store_dir("wb_21cols");
        let opts = FjallOptions {
            write_buffer_bytes: Some(MIN_WRITE_BUFFER_BYTES),
            memtable_bytes: Some(4 * 1024 * 1024),
            flush_workers: Some(1),
            compaction_workers: Some(1),
            ..Default::default()
        };
        let store = FjallStore::open_with_options(&dir, opts).expect("open");

        // Spread ~64 KiB across all 21 columns (~1.34 MiB total > 1 MiB budget),
        // with every single column below the old 128 KiB threshold.
        let payload = vec![0xabu8; 4096];
        for round in 0u32..16 {
            let mut batch = WriteBatch::new();
            let key = round.to_be_bytes();
            for column in Column::ALL {
                batch.put(column, key, payload.clone());
            }
            store.write_batch(&batch).expect("write batch");
        }

        let first_rotate_ts = store.last_wb_rotate_elapsed_ms.load(Ordering::Relaxed);
        assert!(
            first_rotate_ts > 0,
            "expected write-buffer enforcement to rotate even when all columns are < 128 KiB"
        );

        // Syncing a batch can itself take longer than the cooldown. Exercise
        // both sides of the boundary independent of disk and scheduler load.
        let deadline = first_rotate_ts + WRITE_BUFFER_ROTATE_INTERVAL_MS;
        store.rotate_over_budget_at(deadline - 1).expect("cooldown");
        assert_eq!(
            store.last_wb_rotate_elapsed_ms.load(Ordering::Relaxed),
            first_rotate_ts,
            "consecutive calls within cooldown must not thrash rotations"
        );

        store
            .rotate_over_budget_at(deadline)
            .expect("next rotation");
        assert_eq!(
            store.last_wb_rotate_elapsed_ms.load(Ordering::Relaxed),
            deadline
        );

        let mut saw_segment = false;
        for _ in 0..100 {
            if store.keyspaces.iter().any(|ks| ks.table_count() > 0) {
                saw_segment = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            saw_segment,
            "expected rotated sub-128 KiB keyspace to flush to disk"
        );

        drop(store);
    }
}
