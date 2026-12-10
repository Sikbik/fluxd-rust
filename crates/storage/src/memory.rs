use std::collections::BTreeMap;
use std::sync::RwLock;

use crate::{Column, KeyValueStore, PrefixVisitor, ReadSnapshot, StoreError, WriteBatch, WriteOp};

type MemoryStoreMap = BTreeMap<(Column, Vec<u8>), Vec<u8>>;

#[derive(Default)]
pub struct MemoryStore {
    inner: RwLock<MemoryStoreMap>,
}

struct MemorySnapshot {
    inner: MemoryStoreMap,
}

impl ReadSnapshot for MemorySnapshot {
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.inner.get(&(column, key.to_vec())).cloned())
    }

    fn scan_prefix(
        &self,
        column: Column,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let mut results = Vec::new();
        let start = (column, prefix.to_vec());
        for ((entry_column, key), value) in self.inner.range(start..) {
            if *entry_column != column || !key.starts_with(prefix) {
                break;
            }
            results.push((key.clone(), value.clone()));
        }
        Ok(results)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        let start = (column, prefix.to_vec());
        for ((entry_column, key), value) in self.inner.range(start..) {
            if *entry_column != column || !key.starts_with(prefix) {
                break;
            }
            visitor(key.as_slice(), value.as_slice())?;
        }
        Ok(())
    }

    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        let start = (column, prefix.to_vec());
        Ok(self
            .inner
            .range(start..)
            .next()
            .is_some_and(|((entry_column, key), _)| {
                *entry_column == column && key.starts_with(prefix)
            }))
    }
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl KeyValueStore for MemoryStore {
    fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let guard = self.inner.read().expect("memory store lock");
        Ok(guard.get(&(column, key.to_vec())).cloned())
    }

    fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let mut guard = self.inner.write().expect("memory store lock");
        guard.insert((column, key.to_vec()), value.to_vec());
        Ok(())
    }

    fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
        let mut guard = self.inner.write().expect("memory store lock");
        guard.remove(&(column, key.to_vec()));
        Ok(())
    }

    fn scan_prefix(
        &self,
        column: Column,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let guard = self.inner.read().expect("memory store lock");
        let mut results = Vec::new();
        let start = (column, prefix.to_vec());
        for ((entry_column, key), value) in guard.range(start..) {
            if *entry_column != column || !key.starts_with(prefix) {
                break;
            }
            results.push((key.clone(), value.clone()));
        }
        Ok(results)
    }

    fn for_each_prefix<'a>(
        &self,
        column: Column,
        prefix: &[u8],
        visitor: &mut PrefixVisitor<'a>,
    ) -> Result<(), StoreError> {
        let guard = self.inner.read().expect("memory store lock");
        let start = (column, prefix.to_vec());
        for ((entry_column, key), value) in guard.range(start..) {
            if *entry_column != column || !key.starts_with(prefix) {
                break;
            }
            visitor(key.as_slice(), value.as_slice())?;
        }
        Ok(())
    }

    fn has_prefix(&self, column: Column, prefix: &[u8]) -> Result<bool, StoreError> {
        let guard = self.inner.read().expect("memory store lock");
        let start = (column, prefix.to_vec());
        Ok(guard
            .range(start..)
            .next()
            .is_some_and(|((entry_column, key), _)| {
                *entry_column == column && key.starts_with(prefix)
            }))
    }

    fn snapshot(&self) -> Box<dyn ReadSnapshot> {
        let guard = self.inner.read().expect("memory store lock");
        Box::new(MemorySnapshot {
            inner: guard.clone(),
        })
    }

    fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
        let mut guard = self.inner.write().expect("memory store lock");
        for op in batch.iter() {
            match op {
                WriteOp::Put { column, key, value } => {
                    guard.insert(
                        (*column, key.as_slice().to_vec()),
                        value.as_slice().to_vec(),
                    );
                }
                WriteOp::Delete { column, key } => {
                    guard.remove(&(*column, key.as_slice().to_vec()));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_filter_columns_roundtrip_and_batch_delete() {
        let store = MemoryStore::new();
        let block_hash = [0x42u8; 32];
        let filter_bytes = vec![0x01, 0xaa, 0xbb, 0xcc];
        let header_record = [0x99u8; 64];

        let mut batch = WriteBatch::new();
        batch.put(Column::BlockFilter, block_hash, filter_bytes.clone());
        batch.put(Column::BlockFilterHeader, block_hash, header_record);
        store.write_batch(&batch).expect("write batch");

        assert_eq!(
            store
                .get(Column::BlockFilter, &block_hash)
                .expect("get filter"),
            Some(filter_bytes.clone())
        );
        assert_eq!(
            store
                .get(Column::BlockFilterHeader, &block_hash)
                .expect("get filter header"),
            Some(header_record.to_vec())
        );

        let snap = store.snapshot();
        let mut del = WriteBatch::new();
        del.delete(Column::BlockFilter, block_hash);
        del.delete(Column::BlockFilterHeader, block_hash);
        store.write_batch(&del).expect("delete batch");

        assert_eq!(
            snap.get(Column::BlockFilter, &block_hash)
                .expect("snap filter"),
            Some(filter_bytes)
        );
        assert_eq!(
            store
                .get(Column::BlockFilter, &block_hash)
                .expect("deleted filter"),
            None
        );
        assert_eq!(
            store
                .get(Column::BlockFilterHeader, &block_hash)
                .expect("deleted filter header"),
            None
        );
    }
}
