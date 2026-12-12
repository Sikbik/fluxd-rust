//! Coverage of optional indexes. A single record shares the active tip across
//! indexes and carries a schema version and completeness bit for each one.
//! Keeping this in the same batch as best_block also covers buffered IBD writes.

use fluxd_consensus::Hash256;
use fluxd_storage::{Column, KeyValueStore, StoreError, WriteBatch};

use crate::index::ChainTip;
use crate::state::{ChainState, ChainStateError, ChainStateOptions};

pub(crate) const COVERAGE_KEY: &[u8] = b"secondary_index_coverage";
const FORMAT: u8 = 1;
const RECORD_LEN: usize = 1 + 4 + 32 + 1 + 4 * SecondaryIndex::ALL.len();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SecondaryIndex {
    Tx = 0,
    Address = 1,
    Spent = 2,
    Timestamp = 3,
    BlockFilter = 4,
}

impl SecondaryIndex {
    pub const ALL: [Self; 5] = [
        Self::Tx,
        Self::Address,
        Self::Spent,
        Self::Timestamp,
        Self::BlockFilter,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Tx => "txindex",
            Self::Address => "addressindex",
            Self::Spent => "spentindex",
            Self::Timestamp => "timestampindex",
            Self::BlockFilter => "blockfilterindex",
        }
    }

    pub const fn version_key(self) -> &'static [u8] {
        match self {
            Self::Tx => b"txindex_version",
            Self::Address => b"addressindex_version",
            Self::Spent => b"spentindex_version",
            Self::Timestamp => b"timestampindex_version",
            Self::BlockFilter => b"blockfilterindex_version",
        }
    }

    pub const fn version(self) -> u32 {
        1
    }

    pub const fn columns(self) -> &'static [Column] {
        match self {
            Self::Tx => &[Column::TxIndex],
            Self::Address => &[Column::AddressOutpoint, Column::AddressDelta],
            Self::Spent => &[Column::SpentIndex],
            Self::Timestamp => &[Column::TimestampIndex, Column::BlockTimestamp],
            Self::BlockFilter => &[Column::BlockFilter, Column::BlockFilterHeader],
        }
    }

    pub fn enabled(self, opts: ChainStateOptions) -> bool {
        match self {
            Self::Tx => opts.index_tx,
            Self::Address => opts.index_address,
            Self::Spent => opts.index_spent,
            Self::Timestamp => opts.index_timestamp,
            Self::BlockFilter => opts.block_filter_index,
        }
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IndexCoverage(u8);

impl IndexCoverage {
    fn enabled(opts: ChainStateOptions) -> Self {
        let mut mask = 0;
        for index in SecondaryIndex::ALL {
            if index.enabled(opts) {
                mask |= index.bit();
            }
        }
        Self(mask)
    }

    pub fn contains(self, index: SecondaryIndex) -> bool {
        self.0 & index.bit() != 0
    }

    pub(crate) fn remove(&mut self, index: SecondaryIndex) {
        self.0 &= !index.bit();
    }

    /// Missing, malformed, incompatible and stale metadata never proves coverage.
    /// This also permits opening pre-marker databases without a mandatory resync.
    pub fn read_at<S: KeyValueStore>(
        store: &S,
        height: i32,
        hash: &Hash256,
    ) -> Result<Self, StoreError> {
        let Some(bytes) = store.get(Column::Meta, COVERAGE_KEY)? else {
            return Ok(Self::default());
        };
        if bytes.len() != RECORD_LEN
            || bytes[0] != FORMAT
            || height < 0
            || bytes[1..5] != height.to_le_bytes()
            || bytes[5..37] != *hash
            || bytes[37] >> SecondaryIndex::ALL.len() != 0
        {
            return Ok(Self::default());
        }
        let mut coverage = Self(bytes[37]);
        for (index, version) in SecondaryIndex::ALL
            .into_iter()
            .zip(bytes[38..].as_chunks::<4>().0)
        {
            if *version != index.version().to_le_bytes() {
                coverage.remove(index);
            }
        }
        Ok(coverage)
    }

    pub(crate) fn write_at(self, batch: &mut WriteBatch, height: i32, hash: &Hash256) {
        if self.0 == 0 || height < 0 {
            batch.delete(Column::Meta, COVERAGE_KEY);
            return;
        }
        let mut bytes = [0; RECORD_LEN];
        bytes[0] = FORMAT;
        bytes[1..5].copy_from_slice(&height.to_le_bytes());
        bytes[5..37].copy_from_slice(hash);
        bytes[37] = self.0;
        for (index, version) in SecondaryIndex::ALL
            .into_iter()
            .zip(bytes[38..].as_chunks_mut::<4>().0)
        {
            *version = index.version().to_le_bytes();
        }
        batch.put(Column::Meta, COVERAGE_KEY, bytes);
    }

    /// Must be durable before dropping any keyspace or writing the first replay
    /// batch. Preserve other indexes even if this invocation has them disabled.
    pub fn invalidate<S: KeyValueStore>(
        store: &S,
        tip: &ChainTip,
        selected: &[SecondaryIndex],
    ) -> Result<(), StoreError> {
        let mut coverage = Self::read_at(store, tip.height, &tip.hash)?;
        for &index in selected {
            coverage.remove(index);
        }
        let mut batch = WriteBatch::new();
        coverage.write_at(&mut batch, tip.height, &tip.hash);
        store.write_batch(&batch)?;
        store.sync()
    }
}

impl<S: KeyValueStore> ChainState<S> {
    /// Point reads only. Taking a snapshot here would copy the entire dirty IBD overlay.
    pub fn index_status(&self) -> Result<(Option<ChainTip>, IndexCoverage), ChainStateError> {
        let Some(tip) = self.best_block()? else {
            return Ok((None, IndexCoverage::default()));
        };
        let mut coverage = self.indexes_at(tip.height, &tip.hash)?;
        if coverage.contains(SecondaryIndex::BlockFilter)
            && self.read_block_filter_header(&tip.hash)?.is_none()
        {
            coverage.remove(SecondaryIndex::BlockFilter);
        }
        if coverage.contains(SecondaryIndex::Timestamp)
            && self.read_block_logical_time(&tip.hash)?.is_none()
        {
            coverage.remove(SecondaryIndex::Timestamp);
        }
        Ok((Some(tip), coverage))
    }

    pub fn active_indexes(&self) -> Result<IndexCoverage, ChainStateError> {
        self.index_status().map(|(_, ready)| ready)
    }

    pub fn index_ready(&self, index: SecondaryIndex) -> bool {
        self.try_index_ready(index).unwrap_or(false)
    }

    pub(crate) fn require_index(&self, index: SecondaryIndex) -> Result<(), ChainStateError> {
        if !self.try_index_ready(index)? {
            return Err(ChainStateError::IndexUnavailable(index));
        }
        Ok(())
    }

    pub(crate) fn try_index_ready(&self, index: SecondaryIndex) -> Result<bool, ChainStateError> {
        if !index.enabled(self.options()) {
            return Ok(false);
        }
        let Some(tip) = self.best_block()? else {
            return Ok(false);
        };
        let coverage = IndexCoverage::read_at(self.store(), tip.height, &tip.hash)?;
        if !coverage.contains(index) {
            return Ok(false);
        }
        match index {
            SecondaryIndex::BlockFilter => Ok(self.read_block_filter_header(&tip.hash)?.is_some()),
            SecondaryIndex::Timestamp => Ok(self.read_block_logical_time(&tip.hash)?.is_some()),
            _ => Ok(true),
        }
    }

    pub(crate) fn indexes_at(
        &self,
        height: i32,
        hash: &Hash256,
    ) -> Result<IndexCoverage, ChainStateError> {
        let enabled = IndexCoverage::enabled(self.options());
        if enabled.0 == 0 {
            return Ok(enabled);
        }
        let coverage = IndexCoverage::read_at(self.store(), height, hash)?;
        Ok(IndexCoverage(coverage.0 & enabled.0))
    }

    /// Only a fresh genesis or a complete offline replay may establish coverage.
    /// Connecting a suffix or rolling back to a previously indexed height cannot.
    pub(crate) fn indexes_for_connect(
        &self,
        height: i32,
        prev: &Hash256,
    ) -> Result<IndexCoverage, ChainStateError> {
        if height != 0 {
            return self.indexes_at(height - 1, prev);
        }
        let mut coverage = IndexCoverage::enabled(self.options());
        for index in SecondaryIndex::ALL {
            if coverage.contains(index) {
                for &column in index.columns() {
                    if self.store().has_prefix(column, &[])? {
                        coverage.remove(index);
                        break;
                    }
                }
            }
        }
        Ok(coverage)
    }

    /// Called under the offline rebuild writer lock after replaying every active
    /// block. Sync the data before atomically publishing its version and coverage.
    pub fn publish_rebuilt_index(
        &self,
        index: SecondaryIndex,
        expected: &ChainTip,
    ) -> Result<(), ChainStateError> {
        self.sync()?;
        if !index.enabled(self.options())
            || !self
                .best_block()?
                .is_some_and(|tip| tip.hash == expected.hash && tip.height == expected.height)
            || self.height_hash(expected.height)? != Some(expected.hash)
            || self.snapshot_base()?.is_some()
        {
            return Err(ChainStateError::CorruptIndex(
                "cannot publish index without complete active chain history at the rebuild tip",
            ));
        }
        let mut coverage = IndexCoverage::read_at(self.store(), expected.height, &expected.hash)?;
        coverage.0 |= index.bit();
        let mut batch = WriteBatch::new();
        batch.put(
            Column::Meta,
            index.version_key(),
            index.version().to_le_bytes(),
        );
        coverage.write_at(&mut batch, expected.height, &expected.hash);
        self.commit_batch(batch)?;
        self.sync()?;
        Ok(())
    }
}

/// Use the same logical clock and key encoding for live blocks and offline replay.
pub fn put_timestamp(
    batch: &mut WriteBatch,
    hash: &Hash256,
    time: u32,
    previous: Option<u32>,
) -> u32 {
    let logical = previous.map_or(time, |prev| time.max(prev.saturating_add(1)));
    let mut key = [0; 36];
    key[..4].copy_from_slice(&logical.to_be_bytes());
    key[4..].copy_from_slice(hash);
    batch.put(Column::TimestampIndex, key, []);
    batch.put(Column::BlockTimestamp, hash, logical.to_be_bytes());
    logical
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_storage::memory::MemoryStore;

    #[test]
    fn coverage_requires_exact_tip_height_format_and_per_index_schema() {
        let store = MemoryStore::new();
        let hash = [3; 32];
        let read = |height, tip: &Hash256| IndexCoverage::read_at(&store, height, tip).unwrap();
        assert_eq!(read(42, &hash), IndexCoverage::default());
        let all = IndexCoverage::enabled(ChainStateOptions {
            block_filter_index: true,
            ..ChainStateOptions::full()
        });
        let mut batch = WriteBatch::new();
        all.write_at(&mut batch, 42, &hash);
        store.write_batch(&batch).unwrap();
        assert_eq!(read(42, &hash), all);
        assert_eq!(read(41, &hash), IndexCoverage::default());
        assert_eq!(read(42, &[4; 32]), IndexCoverage::default());

        let raw = store.get(Column::Meta, COVERAGE_KEY).unwrap().unwrap();
        let put = |value: &[u8]| store.put(Column::Meta, COVERAGE_KEY, value).unwrap();
        put(&raw[..raw.len() - 1]);
        assert_eq!(read(42, &hash), IndexCoverage::default());
        for offset in [0, 37] {
            let mut changed = raw.clone();
            changed[offset] = 0xff;
            put(&changed);
            assert_eq!(read(42, &hash), IndexCoverage::default());
        }
        for index in SecondaryIndex::ALL {
            let mut changed = raw.clone();
            changed[38 + index as usize * 4] ^= 1;
            put(&changed);
            let mut expected = all;
            expected.remove(index);
            assert_eq!(read(42, &hash), expected);
        }
    }
}
