//! Publish a storage batch and its derived caches as one generation.
//! Only writers take the commit mutex on the fast path. In particular, a point
//! lookup can run inside a storage iterator, so it must never wait for a writer
//! holding or acquiring a storage lock.

use super::*;
use std::sync::MutexGuard;

/// Hold on to the already validated tree only while preparing an immutable
/// publication. Mutable batches and dry runs can move the bytes straight in.
pub(super) struct TreeUpdate<T> {
    tree: T,
    bytes: Vec<u8>,
    root: Option<Hash256>,
}

impl<T> TreeUpdate<T> {
    pub(super) fn stage(
        batch: &mut WriteBatch,
        key: &[u8],
        mode: ConnectMode,
        tree: T,
        bytes: Vec<u8>,
        root: Hash256,
    ) -> Option<Box<Self>> {
        if mode != ConnectMode::Prepared {
            batch.put(Column::Meta, key, bytes);
            return None;
        }
        batch.put(Column::Meta, key, bytes.as_slice());
        Some(Box::new(Self {
            tree,
            bytes,
            root: Some(root),
        }))
    }

    // Every metadata put must be valid, including earlier puts to a key
    // overwritten later in the batch. Matching bytes can be consumed once.
    fn read(
        prepared: &mut Option<Box<Self>>,
        bytes: &[u8],
        decode: fn(&[u8]) -> std::io::Result<T>,
        invalid: &'static str,
    ) -> Result<Self, ChainStateError> {
        if let Some(update) = prepared.take_if(|value| value.bytes == bytes) {
            return Ok(*update);
        }
        Ok(Self {
            tree: decode(bytes).map_err(|_| ChainStateError::CorruptIndex(invalid))?,
            bytes: bytes.to_vec(),
            root: None,
        })
    }
}

#[derive(Default)]
struct PreparedTrees {
    sprout: Option<Box<TreeUpdate<SproutTree>>>,
    sapling: Option<Box<TreeUpdate<SaplingTree>>>,
}

pub(super) struct Publication {
    batch: WriteBatch,
    trees: PreparedTrees,
}

impl Publication {
    pub(super) fn connected(
        batch: WriteBatch,
        sprout: Option<Box<TreeUpdate<SproutTree>>>,
        sapling: Option<Box<TreeUpdate<SaplingTree>>>,
    ) -> Self {
        Self {
            batch,
            trees: PreparedTrees { sprout, sapling },
        }
    }

    pub(super) fn into_batch(self) -> WriteBatch {
        self.batch
    }
}

impl From<WriteBatch> for Publication {
    fn from(batch: WriteBatch) -> Self {
        Self {
            batch,
            trees: PreparedTrees::default(),
        }
    }
}

pub(super) fn consensus_lock<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock()
        .expect("poisoned chainstate lock, restart required")
}

impl<S: KeyValueStore> ChainState<S> {
    #[inline]
    pub(super) fn generation(&self) -> u64 {
        self.commit_gen.load(AtomicOrdering::Acquire)
    }

    /// Check under the *same* mutex the writer uses to apply updates. An odd
    /// generation spans the storage write and all cache updates. Reads that
    /// overlap it bypass these caches and cannot later fill them.
    #[inline]
    pub(super) fn cache_at<'a, T>(
        &self,
        cache: &'a Mutex<T>,
        generation: u64,
    ) -> Option<MutexGuard<'a, T>> {
        if generation & 1 != 0 {
            return None;
        }
        let guard = consensus_lock(cache);
        (self.generation() == generation && self.store.check_health().is_ok()).then_some(guard)
    }

    /// For derived structures that cannot fall back to a single point lookup.
    /// Never wait with a cache guard held.
    pub(super) fn published_cache<'a, T>(
        &self,
        cache: &'a Mutex<T>,
    ) -> Result<(u64, MutexGuard<'a, T>), ChainStateError> {
        let guard = consensus_lock(cache);
        let generation = self.generation();
        if generation & 1 == 0 {
            self.store.check_health()?;
            return Ok((generation, guard));
        }
        drop(guard);
        // Lock in writer order so another incoming writer cannot send
        // this reader spinning back around the slow path.
        let _writer = consensus_lock(&self.commit_lock);
        self.store.check_health()?;
        Ok((self.generation(), consensus_lock(cache)))
    }

    /// Keep ordinary fills concurrent with header sync. After two lost
    /// publications, serialize one cold load so it can finish under continuous
    /// commits. Neither path holds a cache mutex during storage I/O.
    pub(super) fn fill_derived_cache<'a, T>(
        &self,
        cache: &'a Mutex<T>,
        ready: impl Fn(&T) -> bool,
        load: impl Fn() -> Result<T, ChainStateError>,
    ) -> Result<MutexGuard<'a, T>, ChainStateError> {
        for _ in 0..2 {
            let (generation, guard) = self.published_cache(cache)?;
            if ready(&guard) {
                return Ok(guard);
            }
            drop(guard);
            let result = load();
            if let Some(mut guard) = self.cache_at(cache, generation) {
                if !ready(&guard) {
                    *guard = result?;
                }
                return Ok(guard);
            }
        }
        let _writer = consensus_lock(&self.commit_lock);
        self.store.check_health()?;
        let guard = consensus_lock(cache);
        if ready(&guard) {
            return Ok(guard);
        }
        drop(guard);
        let loaded = load()?;
        self.store.check_health()?;
        let mut guard = consensus_lock(cache);
        if !ready(&guard) {
            *guard = loaded;
        }
        Ok(guard)
    }

    /// Rebuild missing aggregate metadata from a snapshot. A header-only
    /// write may invalidate an optimistic scan, but must never make startup
    /// retry forever. Never reacquire commit_lock in the serialized pass.
    pub(super) fn ensure_aggregate<T: Copy>(
        &self,
        key: &[u8],
        read: impl Fn() -> Result<Option<T>, ChainStateError>,
        compute: impl Fn() -> Result<T, ChainStateError>,
        encode: impl Fn(T) -> Vec<u8>,
    ) -> Result<T, ChainStateError> {
        let publish = |value| {
            let mut batch = WriteBatch::new();
            batch.put(Column::Meta, key, encode(value));
            self.commit_batch_inner(batch.into())?;
            Ok(value)
        };
        for _ in 0..2 {
            let generation = self.generation();
            if generation & 1 != 0 {
                break;
            }
            if let Some(value) = read()? {
                return Ok(value);
            }
            let result = compute();
            let _writer = consensus_lock(&self.commit_lock);
            if self.generation() == generation {
                return publish(result?);
            }
        }
        let _writer = consensus_lock(&self.commit_lock);
        if let Some(value) = read()? {
            return Ok(value);
        }
        publish(compute()?)
    }

    pub(super) fn commit_publication(
        &self,
        publication: Publication,
    ) -> Result<(), ChainStateError> {
        let _writer = consensus_lock(&self.commit_lock);
        self.commit_batch_inner(publication)
    }

    // Called under commit_lock. Decode fallible cache inputs before the write.
    fn commit_batch_inner(&self, publication: Publication) -> Result<(), ChainStateError> {
        let Publication { batch, trees } = publication;
        let updates = CacheUpdates::prepare(&batch, trees)?;
        assert!(
            !(self.header_cache.is_poisoned()
                || self.utxo_cache.is_poisoned()
                || self.fluxnode_key_cache.is_poisoned()
                || self.fluxnode_payments.is_poisoned()
                || self.shielded_cache.is_poisoned()
                || self.file_meta.is_poisoned()
                || self.utxo_stats_cache.is_poisoned()
                || self.value_pools_cache.is_poisoned()),
            "poisoned chainstate cache, restart required"
        );
        self.commit_gen.fetch_add(1, AtomicOrdering::AcqRel);
        if let Err(error) = self.store.write_batch(&batch) {
            // A backend may report an error after accepting a batch. Discard
            // derived data in either case, then allow a fresh read and retry.
            self.discard_caches();
            self.commit_gen.fetch_add(1, AtomicOrdering::Release);
            return Err(error.into());
        }

        self.publish_updates(updates, batch);

        let result = if self.options.prune_blocks || self.options.prune_undo {
            self.prune_flatfiles()
        } else {
            Ok(())
        };
        // Even if pruning fails after publication, readers must see an even
        // generation. A partial prune could also have changed file metadata.
        if result.is_err() {
            self.discard_caches();
        }
        self.commit_gen.fetch_add(1, AtomicOrdering::Release);
        result
    }

    fn discard_caches(&self) {
        consensus_lock(&self.utxo_cache).inner.clear();
        consensus_lock(&self.header_cache).inner.clear();
        consensus_lock(&self.fluxnode_key_cache).inner.clear();
        *consensus_lock(&self.shielded_cache) = None;
        *consensus_lock(&self.fluxnode_payments) = FluxnodePaymentsCache::new();
        *consensus_lock(&self.file_meta) = FlatFileMetaCache::default();
        *consensus_lock(&self.utxo_stats_cache) = None;
        *consensus_lock(&self.value_pools_cache) = None;
        self.has_unconnected_blocks
            .store(true, AtomicOrdering::Release);
    }

    fn publish_updates(&self, updates: CacheUpdates, batch: WriteBatch) {
        if updates.unconnected_put || updates.unconnected_delete {
            let remaining = !updates.unconnected_delete
                || self
                    .store
                    .has_prefix(Column::UnconnectedBlock, &[])
                    .unwrap_or(true);
            self.has_unconnected_blocks
                .store(remaining, AtomicOrdering::Release);
        }
        if let Some(stats) = updates.stats {
            *consensus_lock(&self.utxo_stats_cache) = Some(stats);
        }
        if let Some(pools) = updates.pools {
            *consensus_lock(&self.value_pools_cache) = Some(pools);
        }
        if updates.clear_trees {
            *consensus_lock(&self.shielded_cache) = None;
        } else if updates.sprout.is_some() || updates.sapling.is_some() {
            if let Some(cache) = consensus_lock(&self.shielded_cache).as_mut() {
                if let Some(TreeUpdate { tree, bytes, root }) = updates.sprout {
                    cache.sprout_root = root.unwrap_or_else(|| sprout_root_hash(&tree));
                    cache.sprout_tree = tree;
                    cache.sprout_bytes = bytes;
                }
                if let Some(TreeUpdate { tree, bytes, root }) = updates.sapling {
                    cache.sapling_root = root.unwrap_or_else(|| sapling_root_hash(&tree));
                    cache.sapling_tree = tree;
                    cache.sapling_bytes = bytes;
                }
            }
        }
        if !updates.headers.is_empty() {
            let mut cache = consensus_lock(&self.header_cache);
            for (hash, entry) in updates.headers {
                match entry {
                    Some(entry) => cache.insert(hash, entry),
                    None => cache.remove(&hash),
                }
            }
        }
        if !updates.keys.is_empty() {
            let mut cache = consensus_lock(&self.fluxnode_key_cache);
            for (key, bytes) in updates.keys {
                match bytes {
                    Some(bytes) => cache.insert(key, bytes),
                    None => cache.remove(&key),
                }
            }
        }
        if !updates.payments.is_empty() {
            let mut cache = consensus_lock(&self.fluxnode_payments);
            if cache.initialized {
                for (key, record) in updates.payments {
                    match record {
                        Some(record) => cache.upsert_record(&record),
                        None => cache.remove_outpoint(&key),
                    }
                }
            }
        }
        {
            let files = &mut *consensus_lock(&self.file_meta);
            updates
                .blocks
                .apply(&mut files.blocks, &mut files.blocks_high);
            updates.undo.apply(&mut files.undo, &mut files.undo_high);
        }

        // Consume the original values under one lock per batch. Avoid making
        // another list or copying script data for every output.
        let mut cache = consensus_lock(&self.utxo_cache);
        for op in batch.into_ops() {
            match op {
                WriteOp::Put {
                    column: Column::Utxo,
                    key,
                    value,
                } => {
                    if let Some(key) = OutPointKey::from_slice(key.as_slice()) {
                        cache.insert(key, value.into_vec().into_boxed_slice());
                    }
                }
                WriteOp::Delete {
                    column: Column::Utxo,
                    key,
                } => {
                    if let Some(key) = OutPointKey::from_slice(key.as_slice()) {
                        cache.remove(&key);
                    }
                }
                _ => {}
            }
        }
    }
}

impl<K: Copy + Eq + std::hash::Hash, V> SlabLruCache<K, V> {
    fn clear(&mut self) {
        let capacity = self.capacity;
        *self = Self::new(self.max_capacity);
        self.capacity = capacity;
    }
}

#[derive(Default)]
struct FileUpdates {
    tracked: Option<Option<TrackedFlatFile>>,
    last_file: Option<Option<u32>>,
    last_len: Option<Option<u64>>,
}

impl FileUpdates {
    fn apply(self, tracked: &mut Option<TrackedFlatFile>, high: &mut Option<Option<(u32, u64)>>) {
        if let Some(next) = self.tracked {
            *tracked = next;
        }
        if self.last_file.is_some() || self.last_len.is_some() {
            *high = self
                .last_file
                .flatten()
                .zip(self.last_len.flatten())
                .map(Some);
        }
    }
}

#[derive(Default)]
struct CacheUpdates {
    stats: Option<Option<UtxoStats>>,
    pools: Option<Option<ValuePools>>,
    headers: Vec<(Hash256, Option<HeaderEntry>)>,
    keys: Vec<(Hash256, Option<Arc<[u8]>>)>,
    payments: Vec<(OutPointKey, Option<FluxnodeRecord>)>,
    sprout: Option<TreeUpdate<SproutTree>>,
    sapling: Option<TreeUpdate<SaplingTree>>,
    clear_trees: bool,
    blocks: FileUpdates,
    undo: FileUpdates,
    unconnected_put: bool,
    unconnected_delete: bool,
}

impl CacheUpdates {
    fn prepare(batch: &WriteBatch, mut trees: PreparedTrees) -> Result<Self, ChainStateError> {
        let mut updates = Self::default();
        for op in batch.iter() {
            let (column, key, value) = match op {
                WriteOp::Put { column, key, value } => {
                    (*column, key.as_slice(), Some(value.as_slice()))
                }
                WriteOp::Delete { column, key } => (*column, key.as_slice(), None),
            };
            match column {
                Column::Meta => updates.meta(key, value, &mut trees)?,
                Column::HeaderIndex => {
                    if let Ok(hash) = key.try_into() {
                        let entry = value.map(decode_header_entry).transpose().map_err(|_| {
                            ChainStateError::CorruptIndex("invalid header index entry in batch")
                        })?;
                        updates.headers.push((hash, entry));
                    }
                }
                Column::FluxnodeKey => {
                    if let Ok(hash) = key.try_into() {
                        updates.keys.push((hash, value.map(Arc::from)));
                    }
                }
                Column::Fluxnode => {
                    let key = OutPointKey::from_slice(key).ok_or(ChainStateError::CorruptIndex(
                        "invalid fluxnode key in batch",
                    ))?;
                    let record = value.map(FluxnodeRecord::decode).transpose().map_err(|_| {
                        ChainStateError::CorruptIndex("invalid fluxnode record bytes in batch")
                    })?;
                    if record
                        .as_ref()
                        .is_some_and(|r| outpoint_key_bytes(&r.collateral) != key)
                    {
                        return Err(ChainStateError::CorruptIndex(
                            "fluxnode key mismatch in batch",
                        ));
                    }
                    updates.payments.push((key, record));
                }
                Column::UnconnectedBlock => {
                    updates.unconnected_put |= value.is_some();
                    updates.unconnected_delete |= value.is_none();
                }
                _ => {}
            }
        }
        Ok(updates)
    }

    fn meta(
        &mut self,
        key: &[u8],
        value: Option<&[u8]>,
        trees: &mut PreparedTrees,
    ) -> Result<(), ChainStateError> {
        match key {
            UTXO_STATS_KEY => {
                self.stats = Some(
                    value
                        .map(UtxoStats::decode)
                        .transpose()
                        .map_err(|_| ChainStateError::CorruptIndex("invalid utxo stats"))?,
                );
            }
            VALUE_POOLS_KEY => {
                self.pools = Some(
                    value
                        .map(ValuePools::decode)
                        .transpose()
                        .map_err(|_| ChainStateError::CorruptIndex("invalid value pools"))?,
                );
            }
            SPROUT_TREE_KEY => {
                if let Some(bytes) = value {
                    self.sprout = Some(TreeUpdate::read(
                        &mut trees.sprout,
                        bytes,
                        sprout_tree_from_bytes,
                        "invalid sprout tree",
                    )?);
                } else {
                    self.clear_trees = true;
                }
            }
            SAPLING_TREE_KEY => {
                if let Some(bytes) = value {
                    self.sapling = Some(TreeUpdate::read(
                        &mut trees.sapling,
                        bytes,
                        sapling_tree_from_bytes,
                        "invalid sapling tree",
                    )?);
                } else {
                    self.clear_trees = true;
                }
            }
            META_BLOCK_FILES_LAST_FILE_KEY | META_UNDO_FILES_LAST_FILE_KEY => {
                let files = if key == META_BLOCK_FILES_LAST_FILE_KEY {
                    &mut self.blocks
                } else {
                    &mut self.undo
                };
                files.last_file = Some(
                    value
                        .and_then(|v| v.try_into().ok())
                        .map(u32::from_le_bytes),
                );
            }
            META_BLOCK_FILES_LAST_LEN_KEY | META_UNDO_FILES_LAST_LEN_KEY => {
                let files = if key == META_BLOCK_FILES_LAST_LEN_KEY {
                    &mut self.blocks
                } else {
                    &mut self.undo
                };
                files.last_len = Some(
                    value
                        .and_then(|v| v.try_into().ok())
                        .map(u64::from_le_bytes),
                );
            }
            _ => {
                let (files, file_id) = if let Some(id) = parse_block_file_info_key(key) {
                    (&mut self.blocks, id)
                } else if let Some(id) = parse_undo_file_info_key(key) {
                    (&mut self.undo, id)
                } else {
                    return Ok(());
                };
                files.tracked = Some(
                    value
                        .and_then(FlatFileInfo::decode)
                        .map(|info| TrackedFlatFile { file_id, info }),
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_tree_reuse_requires_the_exact_final_value() {
        let mut original = empty_sprout_tree();
        original
            .append(crate::shielded::SproutNode::from_hash(&[1; 32]))
            .unwrap();
        let mut replacement = empty_sprout_tree();
        replacement
            .append(crate::shielded::SproutNode::from_hash(&[2; 32]))
            .unwrap();
        let bytes = sprout_tree_to_bytes(&original).unwrap();
        let newer = sprout_tree_to_bytes(&replacement).unwrap();
        assert_eq!(bytes.len(), newer.len());
        let root = sprout_root_hash(&original);
        for mode in [
            ConnectMode::Proposal,
            ConnectMode::MutableBatch,
            ConnectMode::Prepared,
        ] {
            let mut batch = WriteBatch::new();
            let sprout = TreeUpdate::stage(
                &mut batch,
                SPROUT_TREE_KEY,
                mode,
                original.clone(),
                bytes.clone(),
                root,
            );
            assert_eq!(sprout.is_some(), mode == ConnectMode::Prepared);
            batch.put(Column::Meta, SPROUT_TREE_KEY, newer.clone());
            let updates = CacheUpdates::prepare(
                &batch,
                PreparedTrees {
                    sprout,
                    sapling: None,
                },
            )
            .unwrap();
            let update = updates.sprout.unwrap();
            assert_eq!(update.bytes, newer);
            assert_eq!(
                sprout_root_hash(&update.tree),
                sprout_root_hash(&replacement)
            );
            assert_eq!(update.root, None);
        }
        let mut batch = WriteBatch::new();
        batch.put(Column::Meta, SPROUT_TREE_KEY, Vec::new());
        let sprout = TreeUpdate::stage(
            &mut batch,
            SPROUT_TREE_KEY,
            ConnectMode::Prepared,
            original,
            bytes,
            root,
        );
        assert!(matches!(
            CacheUpdates::prepare(
                &batch,
                PreparedTrees {
                    sprout,
                    sapling: None
                }
            ),
            Err(ChainStateError::CorruptIndex("invalid sprout tree"))
        ));
    }
}
