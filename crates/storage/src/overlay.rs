//! Write-back in-memory storage overlay for high-throughput IBD batching.
//!
//! When buffering is enabled, [`WriteOverlayStore`] absorbs [`WriteBatch`], `put`, and `delete`
//! mutations into per-column sorted maps in memory, coalescing repeated overwrites (e.g. `Meta`
//! chain tip, UTXO stats, value pools, FluxNode state) and transient UTXO create+spend pairs into
//! a single atomic [`WriteBatch`] on [`WriteOverlayStore::flush`].
//!
//! When buffering is inactive and no dirty entries remain, every read and write passes straight
//! through to the inner store, subject to the same publication barrier as a flush.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use smallvec::SmallVec;

use crate::{
    Column, Durability, KeyValueStore, PrefixVisitor, ReadSnapshot, ScanResult, StoreError,
    WriteBatch, WriteOp,
};

const COLUMN_COUNT: usize = Column::ALL.len();

/// Inline storage for overlay keys: covers 36-byte UTXO outpoints, 32-byte hashes,
/// 8-byte height keys, and all metadata keys without heap allocation.
type OverlayKey = SmallVec<[u8; 40]>;

/// Inline storage for overlay values: covers standard P2PKH (39B) and P2SH (37B)
/// UTXO entries, tx locations, and metadata records without heap allocation.
type OverlayValue = SmallVec<[u8; 48]>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayFlushStats {
    pub absorbed_ops: u64,
    pub flushed_ops: u64,
    pub coalesced_ops: u64,
    pub flushed_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayMetrics {
    pub active: bool,
    pub dirty_ops: usize,
    pub dirty_bytes: usize,
    pub total_absorbed_ops: u64,
    pub total_flushed_ops: u64,
    pub total_coalesced_ops: u64,
    pub flush_count: u64,
}

struct OverlayState {
    columns: [BTreeMap<OverlayKey, Option<OverlayValue>>; COLUMN_COUNT],
    dirty_ops: usize,
    dirty_bytes: usize,
    pending_absorbed_ops: u64,
    total_absorbed_ops: u64,
    total_flushed_ops: u64,
    total_coalesced_ops: u64,
    flush_count: u64,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            columns: std::array::from_fn(|_| BTreeMap::new()),
            dirty_ops: 0,
            dirty_bytes: 0,
            pending_absorbed_ops: 0,
            total_absorbed_ops: 0,
            total_flushed_ops: 0,
            total_coalesced_ops: 0,
            flush_count: 0,
        }
    }
}

impl OverlayState {
    fn apply_put(&mut self, column: Column, key: OverlayKey, value: OverlayValue) {
        let key_len = key.len();
        let val_len = value.len();
        let map = &mut self.columns[column.index()];
        self.pending_absorbed_ops = self.pending_absorbed_ops.saturating_add(1);
        self.total_absorbed_ops = self.total_absorbed_ops.saturating_add(1);
        match map.insert(key, Some(value)) {
            None => {
                self.dirty_ops = self.dirty_ops.saturating_add(1);
                self.dirty_bytes = self
                    .dirty_bytes
                    .saturating_add(key_len)
                    .saturating_add(val_len);
            }
            Some(prev) => {
                let prev_val_len = prev.as_ref().map_or(0, SmallVec::len);
                self.dirty_bytes = self
                    .dirty_bytes
                    .saturating_sub(prev_val_len)
                    .saturating_add(val_len);
            }
        }
    }

    fn apply_delete(&mut self, column: Column, key: OverlayKey) {
        let key_len = key.len();
        let map = &mut self.columns[column.index()];
        self.pending_absorbed_ops = self.pending_absorbed_ops.saturating_add(1);
        self.total_absorbed_ops = self.total_absorbed_ops.saturating_add(1);
        match map.insert(key, None) {
            None => {
                self.dirty_ops = self.dirty_ops.saturating_add(1);
                self.dirty_bytes = self.dirty_bytes.saturating_add(key_len);
            }
            Some(prev) => {
                let prev_val_len = prev.as_ref().map_or(0, SmallVec::len);
                self.dirty_bytes = self.dirty_bytes.saturating_sub(prev_val_len);
            }
        }
    }

    fn build_flush_batch(&self, base: &impl KeyValueStore) -> Result<WriteBatch, StoreError> {
        let mut batch = WriteBatch::new();
        batch.reserve(self.dirty_ops);
        for column in Column::ALL {
            let map = &self.columns[column.index()];
            for (key, value) in map {
                match value {
                    Some(bytes) => batch.put(column, key.as_slice(), bytes.as_slice()),
                    // Short-lived IBD undo often expires before its first
                    // flush. A reconnect can overwrite an older row, so only
                    // omit the delete after checking the stable base.
                    None if column == Column::BlockUndo
                        && base.get(column, key.as_slice())?.is_none() => {}
                    None => batch.delete(column, key.as_slice()),
                }
            }
        }
        Ok(batch)
    }

    fn clear_after_flush(&mut self, flushed_ops: u64) -> OverlayFlushStats {
        let absorbed_ops = self.pending_absorbed_ops;
        let coalesced_ops = absorbed_ops.saturating_sub(flushed_ops);
        let flushed_bytes = self.dirty_bytes;

        for map in &mut self.columns {
            map.clear();
        }
        self.dirty_ops = 0;
        self.dirty_bytes = 0;
        self.pending_absorbed_ops = 0;
        self.total_flushed_ops = self.total_flushed_ops.saturating_add(flushed_ops);
        self.total_coalesced_ops = self.total_coalesced_ops.saturating_add(coalesced_ops);
        self.flush_count = self.flush_count.saturating_add(1);

        OverlayFlushStats {
            absorbed_ops,
            flushed_ops,
            coalesced_ops,
            flushed_bytes,
        }
    }
}

fn overlay_touches_prefix(map: &BTreeMap<OverlayKey, Option<OverlayValue>>, prefix: &[u8]) -> bool {
    if map.is_empty() {
        return false;
    }
    if prefix.is_empty() {
        return true;
    }
    map.range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
        .next()
        .is_some_and(|(key, _)| key.starts_with(prefix))
}

fn merge_for_each_prefix<'a, F>(
    overlay_map: &BTreeMap<OverlayKey, Option<OverlayValue>>,
    prefix: &[u8],
    base_scan: F,
    visitor: &mut PrefixVisitor<'a>,
) -> Result<(), StoreError>
where
    F: FnOnce(&mut PrefixVisitor<'_>) -> Result<(), StoreError>,
{
    if !overlay_touches_prefix(overlay_map, prefix) {
        return base_scan(visitor);
    }

    let mut ov = overlay_map
        .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
        .take_while(|(k, _)| k.starts_with(prefix))
        .peekable();

    let mut base_visitor = |base_key: &[u8], base_val: &[u8]| -> Result<(), StoreError> {
        while let Some(&(ov_key, _)) = ov.peek() {
            match ov_key.as_slice().cmp(base_key) {
                std::cmp::Ordering::Less => {
                    let (k, opt_v) = ov.next().expect("peeked overlay entry");
                    if let Some(v) = opt_v {
                        visitor(k.as_slice(), v.as_slice())?;
                    }
                }
                std::cmp::Ordering::Equal => {
                    let (k, opt_v) = ov.next().expect("peeked overlay entry");
                    if let Some(v) = opt_v {
                        visitor(k.as_slice(), v.as_slice())?;
                    }
                    return Ok(());
                }
                std::cmp::Ordering::Greater => break,
            }
        }
        visitor(base_key, base_val)
    };

    base_scan(&mut base_visitor)?;

    for (k, opt_v) in ov {
        if let Some(v) = opt_v {
            visitor(k.as_slice(), v.as_slice())?;
        }
    }
    Ok(())
}

pub struct WriteOverlayStore<S> {
    inner: S,
    durability: Arc<Durability>,
    buffering: AtomicBool,
    has_dirty: AtomicBool,
    overlay: RwLock<OverlayState>,
}

impl<S> WriteOverlayStore<S> {
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            durability: Arc::default(),
            buffering: AtomicBool::new(false),
            has_dirty: AtomicBool::new(false),
            overlay: RwLock::new(OverlayState::default()),
        }
    }

    pub fn inner(&self) -> &S {
        &self.inner
    }

    pub fn durability(&self) -> &Arc<Durability> {
        &self.durability
    }

    fn poisoned(&self) -> StoreError {
        self.durability.fail("overlay lock poisoned");
        StoreError::Backend("overlay lock poisoned".into())
    }

    fn read_state(&self) -> Result<RwLockReadGuard<'_, OverlayState>, StoreError> {
        let state = self.overlay.read().map_err(|_| self.poisoned())?;
        // A reader may have waited behind a failed flush.
        self.durability.check()?;
        Ok(state)
    }

    fn write_state(&self) -> Result<RwLockWriteGuard<'_, OverlayState>, StoreError> {
        let state = self.overlay.write().map_err(|_| self.poisoned())?;
        self.durability.check()?;
        Ok(state)
    }

    pub fn is_buffering(&self) -> bool {
        self.buffering.load(Ordering::Acquire)
    }

    pub fn has_dirty(&self) -> bool {
        self.has_dirty.load(Ordering::Acquire)
    }

    pub fn dirty_bytes(&self) -> usize {
        if !self.has_dirty.load(Ordering::Acquire) {
            return 0;
        }
        self.read_state().map_or(0, |state| state.dirty_bytes)
    }

    pub fn metrics(&self) -> OverlayMetrics {
        let active = self.buffering.load(Ordering::Acquire);
        match self.overlay.read() {
            Ok(state) => OverlayMetrics {
                active,
                dirty_ops: state.dirty_ops,
                dirty_bytes: state.dirty_bytes,
                total_absorbed_ops: state.total_absorbed_ops,
                total_flushed_ops: state.total_flushed_ops,
                total_coalesced_ops: state.total_coalesced_ops,
                flush_count: state.flush_count,
            },
            Err(_) => OverlayMetrics {
                active,
                ..OverlayMetrics::default()
            },
        }
    }

    /// Enables write-back buffering into the in-memory overlay.
    pub fn enable_buffering(&self) -> Result<(), StoreError> {
        let _state = self.write_state()?;
        self.durability.check()?;
        if self.buffering.swap(true, Ordering::AcqRel) {
            return Err(StoreError::Backend("overlapping write-back batches".into()));
        }
        Ok(())
    }

    /// Leave write-back mode only after a successful, ordered sync. A racing
    /// write must never trigger an implicit second flush during deactivation.
    pub fn disable_if_clean(&self) -> Result<(), StoreError> {
        let state = self.write_state()?;
        if state.dirty_ops != 0 {
            self.durability
                .fail("unsynced writes during overlay deactivation");
            return self.durability.check();
        }
        self.buffering.store(false, Ordering::Release);
        Ok(())
    }
}

#[cfg(feature = "fjall")]
impl WriteOverlayStore<crate::fjall::FjallStore> {
    /// Rotate only already published memtables. Hold the read lock to exclude
    /// entry into write-back mode and never flush or deactivate the overlay.
    pub fn trim_idle_memtables(&self) -> Result<crate::fjall::IdleMemtableTrim, StoreError> {
        use std::sync::TryLockError;

        let state = match self.overlay.try_read() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => return Ok(crate::fjall::IdleMemtableTrim::Deferred),
            Err(TryLockError::Poisoned(_)) => return Err(self.poisoned()),
        };
        self.durability.check()?;
        if self.is_buffering() || state.dirty_ops != 0 {
            return Ok(crate::fjall::IdleMemtableTrim::Deferred);
        }
        self.inner
            .trim_idle_memtables()
            .inspect_err(|err| self.durability.fail(err))
    }
}

impl<S: KeyValueStore> WriteOverlayStore<S> {
    /// Atomically flushes all buffered overlay writes into the inner store as one [`WriteBatch`].
    pub fn flush(&self) -> Result<OverlayFlushStats, StoreError> {
        self.durability.check()?;
        if !self.has_dirty.load(Ordering::Acquire) {
            return Ok(OverlayFlushStats::default());
        }
        let mut state = self.write_state()?;
        self.flush_locked(&mut state)
    }

    fn flush_locked(&self, state: &mut OverlayState) -> Result<OverlayFlushStats, StoreError> {
        if state.dirty_ops == 0 {
            self.has_dirty.store(false, Ordering::Release);
            return Ok(OverlayFlushStats::default());
        }
        let batch = state
            .build_flush_batch(&self.inner)
            .inspect_err(|e| self.durability.fail(e))?;
        let flushed_ops = batch.len() as u64;
        // Keep the write lock across the barrier and commit. No later references
        // can enter this batch after the files they depend on were synced.
        self.durability.publish(|| self.inner.write_batch(&batch))?;
        let stats = state.clear_after_flush(flushed_ops);
        self.has_dirty.store(false, Ordering::Release);
        Ok(stats)
    }

    /// Flushes if `dirty_bytes >= threshold_bytes`. Returns `Some(stats)` if a flush occurred.
    pub fn flush_if_above(
        &self,
        threshold_bytes: usize,
    ) -> Result<Option<OverlayFlushStats>, StoreError> {
        self.durability.check()?;
        if !self.has_dirty.load(Ordering::Acquire) || threshold_bytes == 0 {
            return Ok(None);
        }
        if self.dirty_bytes() < threshold_bytes {
            return Ok(None);
        }
        Ok(Some(self.flush()?))
    }

    /// Disables write-back buffering and flushes any remaining buffered mutations atomically.
    pub fn disable_and_flush(&self) -> Result<OverlayFlushStats, StoreError> {
        let mut state = self.write_state()?;
        let stats = self.flush_locked(&mut state)?;
        self.buffering.store(false, Ordering::Release);
        Ok(stats)
    }
}

struct OverlaySnapshot {
    base: Box<dyn ReadSnapshot>,
    columns: [BTreeMap<OverlayKey, Option<OverlayValue>>; COLUMN_COUNT],
}

// The snapshot constructor is infallible. Surface a latched failure on every
// read instead of exposing a pending batch while the node shuts down.
struct FailedSnapshot(StoreError);

impl ReadSnapshot for FailedSnapshot {
    fn get(&self, _: Column, _: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Err(StoreError::Backend(self.0.to_string()))
    }

    fn scan_prefix(&self, _: Column, _: &[u8]) -> Result<ScanResult, StoreError> {
        Err(StoreError::Backend(self.0.to_string()))
    }

    fn for_each_prefix<'a>(
        &self,
        _: Column,
        _: &[u8],
        _: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        Err(StoreError::Backend(self.0.to_string()))
    }
}

impl ReadSnapshot for OverlaySnapshot {
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(entry) = self.columns[column.index()].get(key) {
            return Ok(entry.as_ref().map(|v| v.to_vec()));
        }
        self.base.get(column, key)
    }

    fn scan_prefix(&self, column: Column, prefix: &[u8]) -> Result<ScanResult, StoreError> {
        let mut out = Vec::new();
        let mut visitor = |k: &[u8], v: &[u8]| -> Result<(), StoreError> {
            out.push((k.to_vec(), v.to_vec()));
            Ok(())
        };
        self.for_each_prefix(column, prefix, &mut visitor)?;
        Ok(out)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        merge_for_each_prefix(
            &self.columns[column.index()],
            prefix,
            |base_visitor| self.base.for_each_prefix(column, prefix, base_visitor),
            visitor,
        )
    }
}

impl<S: KeyValueStore> KeyValueStore for WriteOverlayStore<S> {
    #[inline]
    fn check_health(&self) -> Result<(), StoreError> {
        self.durability.check()
    }

    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.durability.check()?;
        if !self.has_dirty.load(Ordering::Acquire) {
            return self.inner.get(column, key);
        }
        let state = self.read_state()?;
        if let Some(entry) = state.columns[column.index()].get(key) {
            return Ok(entry.as_ref().map(|v| v.to_vec()));
        }
        self.inner.get(column, key)
    }

    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let mut state = self.write_state()?;
        self.durability.check()?;
        if !self.buffering.load(Ordering::Acquire) && state.dirty_ops == 0 {
            return self
                .durability
                .publish(|| self.inner.put(column, key, value));
        }
        state.apply_put(
            column,
            OverlayKey::from_slice(key),
            OverlayValue::from_slice(value),
        );
        self.has_dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
        let mut state = self.write_state()?;
        self.durability.check()?;
        if !self.buffering.load(Ordering::Acquire) && state.dirty_ops == 0 {
            return self.durability.publish(|| self.inner.delete(column, key));
        }
        state.apply_delete(column, OverlayKey::from_slice(key));
        self.has_dirty.store(true, Ordering::Release);
        Ok(())
    }

    fn scan_prefix(&self, column: Column, prefix: &[u8]) -> Result<ScanResult, StoreError> {
        self.durability.check()?;
        if !self.has_dirty.load(Ordering::Acquire) {
            return self.inner.scan_prefix(column, prefix);
        }
        let mut out = Vec::new();
        let mut visitor = |k: &[u8], v: &[u8]| -> Result<(), StoreError> {
            out.push((k.to_vec(), v.to_vec()));
            Ok(())
        };
        self.for_each_prefix(column, prefix, &mut visitor)?;
        Ok(out)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        self.durability.check()?;
        if !self.has_dirty.load(Ordering::Acquire) {
            return self.inner.for_each_prefix(column, prefix, visitor);
        }
        let state = self.read_state()?;
        merge_for_each_prefix(
            &state.columns[column.index()],
            prefix,
            |base_visitor| self.inner.for_each_prefix(column, prefix, base_visitor),
            visitor,
        )
    }

    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        self.durability.check()?;
        if !self.has_dirty.load(Ordering::Acquire) {
            return self.inner.has_prefix(column, prefix);
        }
        let state = self.read_state()?;
        let map = &state.columns[column.index()];
        if !overlay_touches_prefix(map, prefix) {
            return self.inner.has_prefix(column, prefix);
        }
        // Quick positive check: any live Put in the overlay under this prefix means true.
        if map
            .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(prefix))
            .any(|(_, v)| v.is_some())
        {
            return Ok(true);
        }
        // Otherwise only tombstones exist in overlay; scan merged view to see if any base key survives.
        let mut found = false;
        let mut visitor = |_k: &[u8], _v: &[u8]| -> Result<(), StoreError> {
            found = true;
            Ok(())
        };
        merge_for_each_prefix(
            map,
            prefix,
            |base_visitor| self.inner.for_each_prefix(column, prefix, base_visitor),
            &mut visitor,
        )?;
        Ok(found)
    }

    fn snapshot(&self) -> Box<dyn ReadSnapshot> {
        if let Err(err) = self.durability.check() {
            return Box::new(FailedSnapshot(err));
        }
        if !self.has_dirty.load(Ordering::Acquire) {
            return self.inner.snapshot();
        }
        let state = match self.read_state() {
            Ok(state) => state,
            Err(err) => return Box::new(FailedSnapshot(err)),
        };
        if state.dirty_ops == 0 {
            return self.inner.snapshot();
        }
        let base = self.inner.snapshot();
        let columns = state.columns.clone();
        Box::new(OverlaySnapshot { base, columns })
    }

    fn sync(&self) -> Result<(), StoreError> {
        let flushed = self.flush()?;
        self.durability.check()?;
        if flushed.flushed_ops > 0 && self.inner.batch_is_durable() {
            return Ok(());
        }
        self.inner
            .sync()
            .inspect_err(|err| self.durability.fail(err))
    }

    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        if batch.is_empty() {
            return self.durability.check();
        }
        let mut state = self.write_state()?;
        self.durability.check()?;
        if !self.buffering.load(Ordering::Acquire) && state.dirty_ops == 0 {
            return self.durability.publish(|| self.inner.write_batch(batch));
        }
        for op in batch.iter() {
            match op {
                WriteOp::Put { column, key, value } => {
                    state.apply_put(
                        *column,
                        OverlayKey::from_slice(key.as_slice()),
                        OverlayValue::from_slice(value.as_slice()),
                    );
                }
                WriteOp::Delete { column, key } => {
                    state.apply_delete(*column, OverlayKey::from_slice(key.as_slice()));
                }
            }
        }
        self.has_dirty.store(true, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryStore;
    use std::sync::atomic::AtomicUsize;

    struct UncertainStore {
        data: MemoryStore,
        fail_commit: bool,
        writes: AtomicUsize,
        syncs: AtomicUsize,
    }

    impl KeyValueStore for UncertainStore {
        fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            self.data.write_batch(batch)?;
            if self.fail_commit {
                return Err(StoreError::Backend("lost commit acknowledgement".into()));
            }
            Ok(())
        }
        fn sync(&self) -> Result<(), StoreError> {
            self.syncs.fetch_add(1, Ordering::Relaxed);
            Err(StoreError::Backend("journal sync failed".into()))
        }
        fn get(&self, col: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            self.data.get(col, key)
        }
        fn put(&self, col: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
            self.data.put(col, key, value)
        }
        fn delete(&self, col: Column, key: &[u8]) -> Result<(), StoreError> {
            self.data.delete(col, key)
        }
        fn scan_prefix(&self, col: Column, prefix: &[u8]) -> Result<ScanResult, StoreError> {
            self.data.scan_prefix(col, prefix)
        }
        fn for_each_prefix<'a>(
            &self,
            col: Column,
            prefix: &[u8],
            visitor: &mut PrefixVisitor<'a>,
        ) -> Result<(), StoreError> {
            self.data.for_each_prefix(col, prefix, visitor)
        }
        fn snapshot(&self) -> Box<dyn ReadSnapshot> {
            self.data.snapshot()
        }
    }

    #[test]
    fn uncertain_commit_or_journal_sync_never_replays_an_accepted_batch() {
        for fail_commit in [true, false] {
            let store = WriteOverlayStore::new(UncertainStore {
                data: MemoryStore::new(),
                fail_commit,
                writes: AtomicUsize::new(0),
                syncs: AtomicUsize::new(0),
            });
            store.enable_buffering().unwrap();
            store.put(Column::Meta, b"tip", b"accepted").unwrap();
            assert!(store.sync().is_err());
            assert!(store.sync().is_err());
            assert!(store.disable_and_flush().is_err());
            assert!(store.disable_if_clean().is_err());
            assert!(store.put(Column::Meta, b"tip", b"next").is_err());
            assert_eq!(store.inner().writes.load(Ordering::Relaxed), 1);
            assert_eq!(
                store.inner().syncs.load(Ordering::Relaxed),
                usize::from(!fail_commit)
            );
            assert_eq!(
                store.inner().get(Column::Meta, b"tip").unwrap(),
                Some(b"accepted".to_vec())
            );
        }
    }

    #[test]
    fn failed_publication_barrier_is_sticky_for_tip_flush_and_deactivation() {
        for mode in ["tip", "threshold", "disable", "sync"] {
            let store = WriteOverlayStore::new(MemoryStore::new());
            let calls = Arc::new(AtomicUsize::new(0));
            let count = Arc::clone(&calls);
            let notifications = Arc::new(AtomicUsize::new(0));
            let notices = Arc::clone(&notifications);
            store.durability().configure(
                move || {
                    if count.fetch_add(1, Ordering::Relaxed) == 0 {
                        return Err(StoreError::Backend("injected file sync failure".into()));
                    }
                    Ok(())
                },
                move |_| {
                    notices.fetch_add(1, Ordering::Relaxed);
                },
            );
            let mut batch = WriteBatch::new();
            batch.put(Column::BlockIndex, b"hash", b"new location");
            batch.put(Column::Meta, b"tip", b"new tip");
            if mode == "tip" {
                assert!(store.write_batch(&batch).is_err());
            } else {
                store.enable_buffering().unwrap();
                store.write_batch(&batch).unwrap();
                assert_eq!(calls.load(Ordering::Relaxed), 0);
                match mode {
                    "threshold" => assert!(store.flush_if_above(1).is_err()),
                    "disable" => assert!(store.disable_and_flush().is_err()),
                    _ => assert!(store.sync().is_err()),
                }
                assert!(store.is_buffering());
            }
            assert!(store.sync().is_err());
            assert!(store.disable_if_clean().is_err());
            assert!(store.disable_and_flush().is_err());
            assert!(store.write_batch(&batch).is_err());
            assert!(store.delete(Column::Meta, b"tip").is_err());
            assert!(store.get(Column::Meta, b"tip").is_err());
            assert!(store.snapshot().get(Column::Meta, b"tip").is_err());
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert_eq!(notifications.load(Ordering::Relaxed), 1);
            assert_eq!(store.inner().get(Column::Meta, b"tip").unwrap(), None);
            assert_eq!(
                store.inner().get(Column::BlockIndex, b"hash").unwrap(),
                None
            );
        }
    }

    #[test]
    fn writes_racing_deactivation_cannot_trigger_a_second_flush() {
        let store = WriteOverlayStore::new(MemoryStore::new());
        store.enable_buffering().unwrap();
        store.put(Column::Meta, b"tip", b"durable").unwrap();
        store.sync().unwrap();
        store.put(Column::Meta, b"tip", b"late").unwrap();
        assert!(store.disable_if_clean().is_err());
        assert!(store.is_buffering());
        assert!(store.sync().is_err());
        assert_eq!(store.metrics().flush_count, 1);
        assert_eq!(
            store.inner().get(Column::Meta, b"tip").unwrap(),
            Some(b"durable".to_vec())
        );
    }

    #[test]
    fn expired_inline_undo_never_creates_a_tombstone_but_reconnect_deletes_existing_data() {
        let overlay = WriteOverlayStore::new(MemoryStore::new());
        overlay
            .put(Column::BlockUndo, &[1; 32], b"previous")
            .unwrap();
        overlay.enable_buffering().unwrap();
        assert!(overlay.enable_buffering().is_err());
        for i in 0..64u8 {
            overlay
                .put(Column::BlockUndo, &[i; 32], b"transient")
                .unwrap();
            overlay.delete(Column::BlockUndo, &[i; 32]).unwrap();
        }
        let result = overlay.flush().unwrap();
        assert_eq!(result.absorbed_ops, 128);
        assert_eq!(result.flushed_ops, 1);
        assert!(overlay
            .inner()
            .scan_prefix(Column::BlockUndo, &[])
            .unwrap()
            .is_empty());
        overlay.disable_if_clean().unwrap();
        overlay.durability().fail("injected");
        assert!(overlay.enable_buffering().is_err());
    }

    #[test]
    fn passthrough_writes_directly_when_inactive() {
        let overlay = WriteOverlayStore::new(MemoryStore::new());
        assert!(!overlay.is_buffering());
        overlay.put(Column::Meta, b"tip", b"1").expect("put");
        assert!(!overlay.has_dirty());
        assert_eq!(
            overlay
                .inner()
                .get(Column::Meta, b"tip")
                .expect("inner get"),
            Some(b"1".to_vec())
        );
    }

    #[test]
    fn coalesces_repeated_puts_and_merges_prefix_scans_in_order() {
        let base = MemoryStore::new();
        base.put(Column::Utxo, b"a:0", b"base-a0").unwrap();
        base.put(Column::Utxo, b"a:2", b"base-a2").unwrap();
        base.put(Column::Utxo, b"a:4", b"base-a4").unwrap();
        base.put(Column::Utxo, b"b:0", b"base-b0").unwrap();

        let overlay = WriteOverlayStore::new(base);
        overlay.enable_buffering().unwrap();

        let mut batch1 = WriteBatch::new();
        batch1.put(Column::Utxo, b"a:1".as_slice(), b"ov-a1".as_slice());
        batch1.put(Column::Utxo, b"a:2".as_slice(), b"ov-a2-v1".as_slice());
        batch1.put(Column::Utxo, b"a:5".as_slice(), b"ov-a5".as_slice());
        batch1.delete(Column::Utxo, b"a:4".as_slice());
        overlay.write_batch(&batch1).unwrap();

        let mut batch2 = WriteBatch::new();
        batch2.put(Column::Utxo, b"a:2".as_slice(), b"ov-a2-v2".as_slice());
        batch2.delete(Column::Utxo, b"a:5".as_slice());
        batch2.put(Column::Meta, b"best".as_slice(), b"100".as_slice());
        batch2.put(Column::Meta, b"best".as_slice(), b"101".as_slice());
        overlay.write_batch(&batch2).unwrap();

        // Inner store has NOT been touched yet.
        assert_eq!(overlay.inner().get(Column::Meta, b"best").unwrap(), None);
        assert_eq!(
            overlay.inner().get(Column::Utxo, b"a:2").unwrap(),
            Some(b"base-a2".to_vec())
        );

        // Merged reads see exact latest state in sorted order.
        assert_eq!(
            overlay.get(Column::Meta, b"best").unwrap(),
            Some(b"101".to_vec())
        );
        assert_eq!(overlay.get(Column::Utxo, b"a:4").unwrap(), None);
        assert_eq!(overlay.get(Column::Utxo, b"a:5").unwrap(), None);
        let scanned = overlay.scan_prefix(Column::Utxo, b"a:").unwrap();
        assert_eq!(
            scanned,
            vec![
                (b"a:0".to_vec(), b"base-a0".to_vec()),
                (b"a:1".to_vec(), b"ov-a1".to_vec()),
                (b"a:2".to_vec(), b"ov-a2-v2".to_vec()),
            ]
        );
        assert!(overlay.has_prefix(Column::Utxo, b"a:").unwrap());
        assert!(overlay.has_prefix(Column::Utxo, b"b:").unwrap());
        assert!(!overlay.has_prefix(Column::Utxo, b"z:").unwrap());

        // Snapshot freezes merged view even after subsequent writes and flush.
        let snap = overlay.snapshot();
        overlay.put(Column::Meta, b"best", b"102").unwrap();
        let stats = overlay.disable_and_flush().unwrap();
        assert_eq!(stats.absorbed_ops, 9);
        assert_eq!(stats.flushed_ops, 5); // a:1, a:2, a:4(del), a:5(del), Meta:best
        assert_eq!(stats.coalesced_ops, 4);
        assert!(!overlay.has_dirty());

        // Snapshot still sees pre-102 state.
        assert_eq!(
            snap.get(Column::Meta, b"best").unwrap(),
            Some(b"101".to_vec())
        );
        assert_eq!(snap.scan_prefix(Column::Utxo, b"a:").unwrap(), scanned);

        // Inner store now matches post-flush state.
        assert_eq!(
            overlay.inner().get(Column::Meta, b"best").unwrap(),
            Some(b"102".to_vec())
        );
        assert_eq!(
            overlay.inner().scan_prefix(Column::Utxo, b"a:").unwrap(),
            scanned
        );
    }

    #[test]
    fn has_prefix_returns_false_when_all_base_keys_deleted_in_overlay() {
        let base = MemoryStore::new();
        base.put(Column::Utxo, b"p:1", b"v1").unwrap();
        base.put(Column::Utxo, b"p:2", b"v2").unwrap();

        let overlay = WriteOverlayStore::new(base);
        overlay.enable_buffering().unwrap();
        overlay.delete(Column::Utxo, b"p:1").unwrap();
        assert!(overlay.has_prefix(Column::Utxo, b"p:").unwrap());

        overlay.delete(Column::Utxo, b"p:2").unwrap();
        assert!(!overlay.has_prefix(Column::Utxo, b"p:").unwrap());

        overlay.sync().unwrap();
        assert!(!overlay.inner().has_prefix(Column::Utxo, b"p:").unwrap());
    }

    #[test]
    fn utxo_keys_and_p2pkh_values_stay_inline_without_heap_spill() {
        let outpoint_key = OverlayKey::from_slice(&[0xab; 36]);
        let p2pkh_utxo_val = OverlayValue::from_slice(&[0xcd; 39]);
        assert!(!outpoint_key.spilled());
        assert!(!p2pkh_utxo_val.spilled());
    }
}
