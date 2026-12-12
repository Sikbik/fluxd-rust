use std::fmt;
use std::sync::{Arc, OnceLock};

use smallvec::SmallVec;

pub mod memory;
pub mod overlay;

#[cfg(feature = "fjall")]
pub mod fjall;

#[derive(Debug)]
pub enum StoreError {
    Backend(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Backend(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// A failed write or fsync can leave completion uncertain. All writers for one
/// database share this latch until startup recovery opens a fresh instance.
#[derive(Default)]
pub struct Durability {
    failure: OnceLock<String>,
    on_failure: OnceLock<Box<dyn Fn(&str) + Send + Sync>>,
    before_publish: OnceLock<Box<dyn Fn() -> Result<(), StoreError> + Send + Sync>>,
}

impl Durability {
    /// Install once at startup, before allowing concurrent writers. The barrier
    /// must only sync external data, never call back into the overlay.
    pub fn configure(
        &self,
        before_publish: impl Fn() -> Result<(), StoreError> + Send + Sync + 'static,
        on_failure: impl Fn(&str) + Send + Sync + 'static,
    ) {
        assert!(self.before_publish.set(Box::new(before_publish)).is_ok());
        assert!(self.on_failure.set(Box::new(on_failure)).is_ok());
    }

    pub fn fail(&self, reason: impl fmt::Display) {
        let reason = reason.to_string();
        if self.failure.set(reason).is_ok() {
            if let Some(notify) = self.on_failure.get() {
                notify(self.failure.get().expect("failure recorded"));
            }
        }
    }

    pub fn check(&self) -> Result<(), StoreError> {
        match self.failure.get() {
            Some(reason) => Err(StoreError::Backend(format!(
                "storage halted, restart required after durability failure: {reason}"
            ))),
            None => Ok(()),
        }
    }

    fn publish<T>(&self, write: impl FnOnce() -> Result<T, StoreError>) -> Result<T, StoreError> {
        self.check()?;
        if let Some(sync) = self.before_publish.get() {
            sync().inspect_err(|err| self.fail(err))?;
        }
        self.check()?;
        write().inspect_err(|err| self.fail(err))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum Column {
    BlockIndex,
    HeaderIndex,
    HeightIndex,
    BlockHeader,
    TxIndex,
    SpentIndex,
    Utxo,
    AnchorSprout,
    AnchorSapling,
    NullifierSprout,
    NullifierSapling,
    Fluxnode,
    FluxnodeKey,
    FluxnodeDelegates,
    AddressOutpoint,
    AddressDelta,
    TimestampIndex,
    BlockTimestamp,
    BlockUndo,
    Meta,
    UnconnectedBlock,
    BlockFilter,
    BlockFilterHeader,
}

impl Column {
    pub const ALL: [Column; 23] = [
        Column::BlockIndex,
        Column::HeaderIndex,
        Column::HeightIndex,
        Column::BlockHeader,
        Column::TxIndex,
        Column::SpentIndex,
        Column::Utxo,
        Column::AnchorSprout,
        Column::AnchorSapling,
        Column::NullifierSprout,
        Column::NullifierSapling,
        Column::Fluxnode,
        Column::FluxnodeKey,
        Column::FluxnodeDelegates,
        Column::AddressOutpoint,
        Column::AddressDelta,
        Column::TimestampIndex,
        Column::BlockTimestamp,
        Column::BlockUndo,
        Column::Meta,
        Column::UnconnectedBlock,
        Column::BlockFilter,
        Column::BlockFilterHeader,
    ];

    pub const fn bit(self) -> u32 {
        match self {
            Column::BlockIndex => 1 << 0,
            Column::HeaderIndex => 1 << 1,
            Column::HeightIndex => 1 << 2,
            Column::BlockHeader => 1 << 3,
            Column::TxIndex => 1 << 4,
            Column::SpentIndex => 1 << 5,
            Column::Utxo => 1 << 6,
            Column::AnchorSprout => 1 << 7,
            Column::AnchorSapling => 1 << 8,
            Column::NullifierSprout => 1 << 9,
            Column::NullifierSapling => 1 << 10,
            Column::Fluxnode => 1 << 11,
            Column::FluxnodeKey => 1 << 12,
            Column::FluxnodeDelegates => 1 << 13,
            Column::AddressOutpoint => 1 << 14,
            Column::AddressDelta => 1 << 15,
            Column::TimestampIndex => 1 << 16,
            Column::BlockTimestamp => 1 << 17,
            Column::BlockUndo => 1 << 18,
            Column::Meta => 1 << 19,
            Column::UnconnectedBlock => 1 << 20,
            Column::BlockFilter => 1 << 21,
            Column::BlockFilterHeader => 1 << 22,
        }
    }

    pub const fn index(self) -> usize {
        self.bit().trailing_zeros() as usize
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Column::BlockIndex => "block_index",
            Column::HeaderIndex => "header_index",
            Column::HeightIndex => "height_index",
            Column::BlockHeader => "block_header",
            Column::TxIndex => "tx_index",
            Column::SpentIndex => "spent_index",
            Column::Utxo => "utxo",
            Column::AnchorSprout => "anchor_sprout",
            Column::AnchorSapling => "anchor_sapling",
            Column::NullifierSprout => "nullifier_sprout",
            Column::NullifierSapling => "nullifier_sapling",
            Column::Fluxnode => "fluxnode",
            Column::FluxnodeKey => "fluxnode_key",
            Column::FluxnodeDelegates => "fluxnode_delegates",
            Column::AddressOutpoint => "address_outpoint",
            Column::AddressDelta => "address_delta",
            Column::TimestampIndex => "timestamp_index",
            Column::BlockTimestamp => "block_timestamp",
            Column::BlockUndo => "block_undo",
            Column::Meta => "meta",
            Column::UnconnectedBlock => "unconnected_block",
            Column::BlockFilter => "block_filter",
            Column::BlockFilterHeader => "block_filter_header",
        }
    }
}

#[derive(Clone, Debug)]
pub struct WriteKey(SmallVec<[u8; 80]>);

impl WriteKey {
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl AsRef<[u8]> for WriteKey {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl From<Vec<u8>> for WriteKey {
    fn from(value: Vec<u8>) -> Self {
        Self(SmallVec::from_vec(value))
    }
}

impl From<&[u8]> for WriteKey {
    fn from(value: &[u8]) -> Self {
        Self(SmallVec::from_slice(value))
    }
}

impl<const N: usize> From<[u8; N]> for WriteKey {
    fn from(value: [u8; N]) -> Self {
        Self(SmallVec::from_slice(&value))
    }
}

impl<const N: usize> From<&[u8; N]> for WriteKey {
    fn from(value: &[u8; N]) -> Self {
        Self(SmallVec::from_slice(value))
    }
}

#[derive(Clone, Debug)]
pub struct WriteValue(SmallVec<[u8; 32]>);

impl WriteValue {
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.0.into_vec()
    }
}

impl AsRef<[u8]> for WriteValue {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl From<Vec<u8>> for WriteValue {
    fn from(value: Vec<u8>) -> Self {
        Self(SmallVec::from_vec(value))
    }
}

impl From<&[u8]> for WriteValue {
    fn from(value: &[u8]) -> Self {
        Self(SmallVec::from_slice(value))
    }
}

impl<const N: usize> From<[u8; N]> for WriteValue {
    fn from(value: [u8; N]) -> Self {
        Self(SmallVec::from_slice(&value))
    }
}

impl<const N: usize> From<&[u8; N]> for WriteValue {
    fn from(value: &[u8; N]) -> Self {
        Self(SmallVec::from_slice(value))
    }
}

#[derive(Clone, Debug)]
pub enum WriteOp {
    Put {
        column: Column,
        key: WriteKey,
        value: WriteValue,
    },
    Delete {
        column: Column,
        key: WriteKey,
    },
}

#[derive(Clone, Debug, Default)]
pub struct WriteBatch {
    ops: Vec<WriteOp>,
}

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve(&mut self, additional: usize) {
        self.ops.reserve(additional);
    }

    pub fn put(&mut self, column: Column, key: impl Into<WriteKey>, value: impl Into<WriteValue>) {
        self.ops.push(WriteOp::Put {
            column,
            key: key.into(),
            value: value.into(),
        });
    }

    pub fn delete(&mut self, column: Column, key: impl Into<WriteKey>) {
        self.ops.push(WriteOp::Delete {
            column,
            key: key.into(),
        });
    }

    pub fn iter(&self) -> impl Iterator<Item = &WriteOp> {
        self.ops.iter()
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn into_ops(self) -> Vec<WriteOp> {
        self.ops
    }
}

pub type ScanResult = Vec<(Vec<u8>, Vec<u8>)>;
pub type PrefixVisitor<'a> = dyn FnMut(&[u8], &[u8]) -> Result<(), StoreError> + 'a;

/// Point-in-time consistent read view across all columns.
pub trait ReadSnapshot: Send + Sync {
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
    fn scan_prefix(&self, column: Column, prefix: &[u8]) -> Result<ScanResult, StoreError>;
    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError>;
    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        let mut found = false;
        let mut visitor = |_k: &[u8], _v: &[u8]| -> Result<(), StoreError> {
            found = true;
            Ok(())
        };
        self.for_each_prefix(column, prefix, &mut visitor)?;
        Ok(found)
    }
}

pub trait KeyValueStore: Send + Sync {
    /// In-memory views must obey the same failure latch as on-disk reads.
    #[inline]
    fn check_health(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// True only when every successful nonempty batch is durably synced.
    fn batch_is_durable(&self) -> bool {
        false
    }

    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError>;
    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError>;
    fn scan_prefix(&self, column: Column, prefix: &[u8]) -> Result<ScanResult, StoreError>;
    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError>;
    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        let mut found = false;
        let mut visitor = |_k: &[u8], _v: &[u8]| -> Result<(), StoreError> {
            found = true;
            Ok(())
        };
        self.for_each_prefix(column, prefix, &mut visitor)?;
        Ok(found)
    }
    fn snapshot(&self) -> Box<dyn ReadSnapshot>;
    fn sync(&self) -> Result<(), StoreError> {
        Ok(())
    }
    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError>;
}

impl<T: KeyValueStore + ?Sized> KeyValueStore for Arc<T> {
    fn check_health(&self) -> Result<(), StoreError> {
        self.as_ref().check_health()
    }
    fn batch_is_durable(&self) -> bool {
        self.as_ref().batch_is_durable()
    }

    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.as_ref().get(column, key)
    }

    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.as_ref().put(column, key, value)
    }

    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
        self.as_ref().delete(column, key)
    }

    fn scan_prefix(&self, column: Column, prefix: &[u8]) -> Result<ScanResult, StoreError> {
        self.as_ref().scan_prefix(column, prefix)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        self.as_ref().for_each_prefix(column, prefix, visitor)
    }

    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        self.as_ref().has_prefix(column, prefix)
    }

    fn snapshot(&self) -> Box<dyn ReadSnapshot> {
        self.as_ref().snapshot()
    }

    fn sync(&self) -> Result<(), StoreError> {
        self.as_ref().sync()
    }

    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        self.as_ref().write_batch(batch)
    }
}
