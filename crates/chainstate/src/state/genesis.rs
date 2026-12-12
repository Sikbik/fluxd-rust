//! C++ ConnectBlock sets the best block for genesis without updating coins.
//! All three networks use the same coinbase. Keep the block and transaction
//! available to history queries, but never return the output as spendable.
use super::*;

/// Internal byte order. Checked against the genesis constructor for all networks.
pub const GENESIS_COINBASE_TXID: Hash256 = [
    0x3a, 0xa1, 0x3a, 0x6f, 0x0d, 0x16, 0x89, 0xb1, 0x91, 0x56, 0x07, 0x59, 0x9d, 0xf1, 0xa2, 0x81,
    0x20, 0xb9, 0xc3, 0xbf, 0x84, 0x66, 0x00, 0x18, 0x17, 0x7f, 0xc6, 0xb2, 0xd6, 0xae, 0xc7, 0x94,
];
const GENESIS_SCRIPT: [u8; 67] = [
    0x41, 0x04, 0x67, 0x8a, 0xfd, 0xb0, 0xfe, 0x55, 0x48, 0x27, 0x19, 0x67, 0xf1, 0xa6, 0x71, 0x30,
    0xb7, 0x10, 0x5c, 0xd6, 0xa8, 0x28, 0xe0, 0x39, 0x09, 0xa6, 0x79, 0x62, 0xe0, 0xea, 0x1f, 0x61,
    0xde, 0xb6, 0x49, 0xf6, 0xbc, 0x3f, 0x4c, 0xef, 0x38, 0xc4, 0xf3, 0x55, 0x04, 0xe5, 0x1e, 0xc1,
    0x12, 0xde, 0x5c, 0x38, 0x4d, 0xf7, 0xba, 0x0b, 0x8d, 0x57, 0x8a, 0x4c, 0x70, 0x2b, 0x6b, 0xf1,
    0x1d, 0x5f, 0xac,
];

pub(crate) fn legacy_genesis() -> (OutPoint, UtxoEntry) {
    (
        OutPoint {
            hash: GENESIS_COINBASE_TXID,
            index: 0,
        },
        UtxoEntry {
            value: 0,
            script_pubkey: GENESIS_SCRIPT.to_vec(),
            height: 0,
            is_coinbase: true,
            tx_version: None,
        },
    )
}

impl<S: KeyValueStore> ChainState<S> {
    /// Idempotent, constant-time upgrade of the single coin written by old
    /// versions. Run during exclusive startup or before publishing a snapshot.
    /// The exact coin, both address views and the aggregate change together.
    pub fn migrate_genesis_utxo(&self) -> Result<bool, ChainStateError> {
        let (outpoint, expected) = legacy_genesis();
        let Some(mut coin) = self.utxos.get(&outpoint)? else {
            return Ok(false);
        };
        if coin.tx_version == Some(1) {
            coin.tx_version = None;
        }
        if coin != expected {
            return Err(ChainStateError::CorruptIndex("unexpected genesis coin"));
        }
        let mut stats = self.utxo_stats_or_compute()?;
        stats.txouts = stats
            .txouts
            .checked_sub(1)
            .ok_or(ChainStateError::CorruptIndex("missing genesis coin count"))?;
        let mut batch = WriteBatch::new();
        self.utxos.delete(&mut batch, &outpoint);
        self.address_index
            .delete(&mut batch, &coin.script_pubkey, &outpoint);
        self.address_deltas.delete(
            &mut batch,
            &coin.script_pubkey,
            0,
            0,
            &outpoint.hash,
            0,
            false,
        );
        batch.put(Column::Meta, UTXO_STATS_KEY, stats.encode());
        self.commit_batch(batch)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_storage::memory::MemoryStore;

    #[test]
    fn upgrade_only_removes_the_exact_genesis_coin_once() {
        let dir = tempfile::tempdir().unwrap();
        let chain = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path(), 10000).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10000).unwrap(),
        );
        let (outpoint, mut entry) = legacy_genesis();
        entry.value = 1;
        let mut batch = WriteBatch::new();
        chain.utxos.put(&mut batch, &outpoint, &entry);
        chain.commit_batch(batch).unwrap();
        assert!(chain.migrate_genesis_utxo().is_err());
        assert!(chain.utxo_entry(&outpoint).unwrap().is_some());

        entry.value = 0;
        let mut batch = WriteBatch::new();
        chain.utxos.put(&mut batch, &outpoint, &entry);
        chain
            .address_index
            .insert(&mut batch, &entry.script_pubkey, &outpoint);
        batch.put(
            Column::Meta,
            UTXO_STATS_KEY,
            UtxoStats {
                txouts: 2,
                total_amount: 42,
            }
            .encode(),
        );
        chain.commit_batch(batch).unwrap();
        assert!(chain.migrate_genesis_utxo().unwrap());
        assert!(!chain.migrate_genesis_utxo().unwrap());
        assert!(chain.utxo_entry(&outpoint).unwrap().is_none());
        assert_eq!(
            chain.utxo_stats().unwrap().unwrap(),
            UtxoStats {
                txouts: 1,
                total_amount: 42
            }
        );
    }
}
