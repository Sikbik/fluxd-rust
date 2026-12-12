//! The tip, both value pools and every UTXO come from one immutable read view.

use super::*;
use fluxd_storage::ReadSnapshot;

fn snapshot_tip(snapshot: &dyn ReadSnapshot) -> Result<Option<(i32, Hash256)>, ChainStateError> {
    let Some(bytes) = snapshot.get(Column::Meta, b"best_block")? else {
        return Ok(None);
    };
    let hash: Hash256 = bytes
        .try_into()
        .map_err(|_| ChainStateError::CorruptIndex("invalid best block hash"))?;
    let header = snapshot
        .get(Column::HeaderIndex, &hash)?
        .ok_or(ChainStateError::MissingHeader)?;
    let entry = decode_header_entry(&header)
        .map_err(|_| ChainStateError::CorruptIndex("invalid best block header"))?;
    if entry.height < 0 {
        return Err(ChainStateError::CorruptIndex("negative best block height"));
    }
    Ok(Some((entry.height, hash)))
}

impl<S: KeyValueStore> ChainState<S> {
    /// Read a coin and its confirmation tip together without cloning the
    /// entire IBD overlay for a point lookup. The writer guard is released
    /// before optional legacy block I/O.
    pub fn confirmed_coin(
        &self,
        outpoint: &OutPoint,
    ) -> Result<Option<(ChainTip, UtxoEntry)>, ChainStateError> {
        let (tip, mut entry, origin) = {
            let _lock = consensus_lock(&self.commit_lock);
            let Some(entry) = self.utxo_entry(outpoint)? else {
                return Ok(None);
            };
            let tip = self.best_block()?.ok_or(ChainStateError::MissingHeader)?;
            let height =
                i32::try_from(entry.height).map_err(|_| ChainStateError::ValueOutOfRange)?;
            if height > tip.height {
                return Err(ChainStateError::CorruptIndex(
                    "coin height exceeds active tip",
                ));
            }
            let origin = if entry.tx_version.is_none() {
                match self.height_hash(height)? {
                    Some(hash) => self.block_location(&hash)?.map(|location| (hash, location)),
                    None => None,
                }
            } else {
                None
            };
            (tip, entry, origin)
        };
        if let Some((hash, location)) = origin {
            let raw = match self.read_block(location) {
                Ok(bytes) => bytes,
                // The fallback is optional if pruning removed the body.
                Err(_) if self.block_location(&hash)?.is_none() => return Ok(Some((tip, entry))),
                Err(err) => return Err(err),
            };
            let block = Block::consensus_decode(&raw)
                .map_err(|_| ChainStateError::CorruptIndex("invalid coin origin block"))?;
            if block.header.hash() != hash {
                return Err(ChainStateError::CorruptIndex(
                    "coin origin block hash mismatch",
                ));
            }
            for (position, tx) in block.transactions.iter().enumerate() {
                if tx.txid()? != outpoint.hash {
                    continue;
                }
                let output = tx
                    .vout
                    .get(outpoint.index as usize)
                    .ok_or(ChainStateError::CorruptIndex("coin origin output missing"))?;
                if entry.is_coinbase != (position == 0)
                    || output.value != entry.value
                    || output.script_pubkey != entry.script_pubkey
                {
                    return Err(ChainStateError::CorruptIndex("coin origin mismatch"));
                }
                entry.tx_version = Some(tx.version);
                break;
            }
            if entry.tx_version.is_none() {
                return Err(ChainStateError::CorruptIndex(
                    "coin origin transaction missing",
                ));
            }
        }
        Ok(Some((tip, entry)))
    }

    /// V1 is a single SHA-256 over the domain, i32 LE height, raw tip hash,
    /// all coins ordered by the 36-byte outpoint key, then u64 LE coin count.
    /// Each coin is raw txid, u32 LE vout, i64 LE value, CompactSize-prefixed
    /// script, u32 LE creation height and a single 0/1 coinbase byte.
    pub fn utxo_set_info(&self) -> Result<UtxoSetInfo, ChainStateError> {
        let snapshot = self.store.snapshot();
        let tip = snapshot_tip(snapshot.as_ref())?;
        let (height, best_hash) = tip.unwrap_or_default();
        let value_pools = match snapshot.get(Column::Meta, VALUE_POOLS_KEY)? {
            Some(bytes) => ValuePools::decode(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid value pools"))?,
            None => self.replay_value_pools(tip.map(|(height, _)| height), |height| {
                // Legacy databases may lack pool metadata. Select block
                // locations from the snapshot even on this fallback path.
                let hash = snapshot
                    .get(Column::HeightIndex, &crate::index::height_key(height))?
                    .filter(|h| h.len() == 32)
                    .ok_or(ChainStateError::CorruptIndex("missing height index entry"))?;
                Ok(snapshot
                    .get(Column::BlockIndex, &hash)?
                    .and_then(|bytes| BlockIndexEntry::decode(&bytes))
                    .filter(|entry| entry.status & STATUS_HAVE_DATA != 0)
                    .ok_or(ChainStateError::CorruptIndex("missing block index entry"))?
                    .block)
            })?,
        };
        let mut commitment = Sha256::new();
        commitment.update(b"FLUXD-UTXO-COMMIT-V1");
        commitment.update(height.to_le_bytes());
        commitment.update(best_hash);
        // Keep the legacy double-SHA256 serialization for C++ compatibility.
        let mut hasher = Sha256::new();
        hasher.update(best_hash);

        struct UtxoOutput {
            vout: u32,
            value: i64,
            script_pubkey: Vec<u8>,
        }

        fn finalize_tx_group(
            hasher: &mut Sha256,
            outputs: &mut Vec<UtxoOutput>,
            info: &mut UtxoSetInfo,
        ) -> Result<(), StoreError> {
            if outputs.is_empty() {
                return Ok(());
            }

            outputs.sort_unstable_by_key(|output| output.vout);

            info.transactions = info
                .transactions
                .checked_add(1)
                .ok_or_else(|| StoreError::Backend("utxo transactions overflow".to_string()))?;
            info.bytes_serialized = info
                .bytes_serialized
                .checked_add(32)
                .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;

            for output in outputs.iter() {
                let index = output.vout as u64 + 1;
                let index_bytes = update_hash_with_varint(hasher, index);
                info.bytes_serialized = info
                    .bytes_serialized
                    .checked_add(index_bytes)
                    .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;

                hasher.update(output.value.to_le_bytes());
                let script_len = output.script_pubkey.len() as u64;
                let script_len_bytes = update_hash_with_compact_size(hasher, script_len);
                hasher.update(&output.script_pubkey);

                info.bytes_serialized = info
                    .bytes_serialized
                    .checked_add(8)
                    .and_then(|bytes| bytes.checked_add(script_len_bytes))
                    .and_then(|bytes| bytes.checked_add(script_len))
                    .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;
            }

            let end_bytes = update_hash_with_varint(hasher, 0);
            info.bytes_serialized = info
                .bytes_serialized
                .checked_add(end_bytes)
                .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;

            outputs.clear();
            Ok(())
        }

        let mut info = UtxoSetInfo {
            height,
            best_block: best_hash,
            value_pools,
            ..UtxoSetInfo::default()
        };
        let mut previous: Option<OutPointKey> = None;
        let mut current_outputs: Vec<UtxoOutput> = Vec::new();

        let mut visitor = |key: &[u8], value: &[u8]| -> Result<(), StoreError> {
            let key = OutPointKey::from_slice(key)
                .ok_or_else(|| StoreError::Backend("invalid utxo key length".to_string()))?;
            if previous.is_some_and(|prev| prev >= key) {
                return Err(StoreError::Backend(
                    "unordered or duplicate utxo key".to_string(),
                ));
            }
            if previous.is_some_and(|prev| prev.as_bytes()[..32] != key.as_bytes()[..32]) {
                finalize_tx_group(&mut hasher, &mut current_outputs, &mut info)?;
            }
            previous = Some(key);
            let vout = key.to_outpoint().index;
            let entry =
                UtxoEntry::decode(value).map_err(|err| StoreError::Backend(err.to_string()))?;
            commitment.update(key.as_bytes());
            commitment.update(
                UtxoEntry::consensus_bytes(value)
                    .map_err(|err| StoreError::Backend(err.to_string()))?,
            );
            info.txouts = info
                .txouts
                .checked_add(1)
                .ok_or_else(|| StoreError::Backend("utxo txouts overflow".to_string()))?;
            info.total_amount = info
                .total_amount
                .checked_add(entry.value)
                .ok_or_else(|| StoreError::Backend("utxo total overflow".to_string()))?;

            current_outputs.push(UtxoOutput {
                vout,
                value: entry.value,
                script_pubkey: entry.script_pubkey,
            });
            Ok(())
        };

        snapshot.for_each_prefix(Column::Utxo, &[], &mut visitor)?;
        finalize_tx_group(&mut hasher, &mut current_outputs, &mut info)
            .map_err(ChainStateError::Store)?;

        commitment.update(info.txouts.to_le_bytes());
        info.utxo_commitment_v1 = commitment.finalize().into();
        let first = hasher.finalize();
        let second = Sha256::digest(first);
        info.hash_serialized.copy_from_slice(&second);

        Ok(info)
    }

    pub(super) fn compute_value_pools(&self) -> Result<ValuePools, ChainStateError> {
        self.replay_value_pools(self.best_block()?.map(|tip| tip.height), |height| {
            let hash = self
                .height_hash(height)?
                .ok_or(ChainStateError::CorruptIndex("missing height index entry"))?;
            self.block_location(&hash)?
                .ok_or(ChainStateError::CorruptIndex("missing block index entry"))
        })
    }

    fn replay_value_pools(
        &self,
        best_height: Option<i32>,
        block_location: impl Fn(i32) -> Result<FileLocation, ChainStateError>,
    ) -> Result<ValuePools, ChainStateError> {
        let mut pools = ValuePools::default();
        let mut last_progress = Instant::now();
        for height in 0..=best_height.unwrap_or(-1) {
            let location = block_location(height)?;
            let bytes = self.read_block(location)?;
            let block = Block::consensus_decode(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid block bytes"))?;
            let (sprout_delta, sapling_delta) = value_pool_deltas(&block)?;
            pools.sprout = pools
                .sprout
                .checked_add(sprout_delta)
                .ok_or(ChainStateError::ValueOutOfRange)?;
            pools.sapling = pools
                .sapling
                .checked_add(sapling_delta)
                .ok_or(ChainStateError::ValueOutOfRange)?;
            if pools.sprout < 0 || pools.sapling < 0 {
                return Err(ChainStateError::CorruptIndex(
                    "negative shielded value pool",
                ));
            }
            if height > 0 && height % 100_000 == 0 {
                fluxd_log::log_info!(
                    "Rebuilt value pools to height {} (elapsed {:?})",
                    height,
                    last_progress.elapsed()
                );
                last_progress = Instant::now();
            }
        }
        Ok(pools)
    }
}
