//! A compact PoW header omits its Equihash solution, so its supplied hash
//! cannot prove the link to its parent. Authenticate the complete sequence
//! before publishing it. These digests constrain only the compact transport.
//! Full header and block validation use the ordinary consensus checkpoints.
use super::*;
use fluxd_consensus::params::{Checkpoint, Network};

pub(super) const SEGMENTS: &str = include_str!("mainnet_segments.txt");
const DOMAIN: &[u8] = b"FluxCompactHeaders/v1\0";
const INVALID: ChainStateError =
    ChainStateError::InvalidHeader("invalid compact checkpoint segment");

type Row = (Hash256, HeaderEntry);

fn commitment(table: &str, height: i32) -> Option<&str> {
    table.lines().find_map(|line| {
        let (h, hash) = line.split_once(' ')?;
        (h.parse::<i32>().ok()? == height).then_some(hash)
    })
}

fn add_header(digest: &mut Sha256, hash: &Hash256, time: u32, bits: u32) {
    digest.update(hash);
    digest.update(time.to_le_bytes());
    digest.update(bits.to_le_bytes());
}

impl<S: KeyValueStore> ChainState<S> {
    // Only follow links with consecutive heights. A supplied hash alone
    // cannot authenticate the prefix of an interval on a legacy database.
    fn segment_prefix(
        &self,
        start: &Checkpoint,
        end: &Checkpoint,
        mut cursor: Hash256,
        first_height: i32,
    ) -> Result<Sha256, ChainStateError> {
        let mut height = first_height.checked_sub(1).ok_or(INVALID)?;
        if height < start.height || height >= end.height {
            return Err(INVALID);
        }
        // A switch from full headers, or a partially synchronized old DB,
        // can land in the middle of an interval. Walk the exact prefix once.
        // A normal complete batch allocates no prefix.
        let mut prefix = Vec::new();
        while height > start.height {
            let entry = self.header_entry(&cursor)?.ok_or(INVALID)?;
            if entry.height != height || entry.is_failed() {
                return Err(INVALID);
            }
            prefix.push((cursor, entry.time, entry.bits));
            cursor = entry.prev_hash;
            height -= 1;
        }
        if cursor != start.hash {
            return Err(INVALID);
        }
        let mut digest = Sha256::new();
        digest.update(DOMAIN);
        for (hash, time, bits) in prefix.into_iter().rev() {
            add_header(&mut digest, &hash, time, bits);
        }
        Ok(digest)
    }

    fn verify_segment(
        &self,
        start: &Checkpoint,
        end: &Checkpoint,
        suffix: &[Row],
        expected: &str,
    ) -> Result<(), ChainStateError> {
        let (_, first) = suffix.first().ok_or(INVALID)?;
        let mut digest = self.segment_prefix(start, end, first.prev_hash, first.height)?;
        let mut prev = first.prev_hash;
        let mut next = first.height;
        for (hash, entry) in suffix {
            if entry.prev_hash != prev || entry.height != next || entry.is_failed() {
                return Err(INVALID);
            }
            add_header(&mut digest, hash, entry.time, entry.bits);
            prev = *hash;
            next = next.checked_add(1).ok_or(INVALID)?;
        }
        if prev != end.hash || next - 1 != end.height {
            return Err(INVALID);
        }
        if format!("{:x}", digest.finalize()) != expected {
            return Err(ChainStateError::CompactSegmentMismatch);
        }
        Ok(())
    }

    /// Called before a staged batch leaves its source connection. Only a
    /// mismatch after a checkpoint or authenticated local prefix is attributable
    /// to this peer. In-flight and legacy prefixes are checked at commit instead.
    pub fn check_compact_source(
        &self,
        headers: &[CompactBlockHeader],
        first_height: i32,
        params: &ConsensusParams,
    ) -> Result<(), ChainStateError> {
        self.check_source_with_table(headers, first_height, params, SEGMENTS)
    }

    fn check_source_with_table(
        &self,
        headers: &[CompactBlockHeader],
        first_height: i32,
        params: &ConsensusParams,
        table: &str,
    ) -> Result<(), ChainStateError> {
        if params.network != Network::Mainnet || headers.is_empty() {
            return Ok(());
        }
        for interval in params.checkpoints.windows(2) {
            let [start, end] = interval else {
                unreachable!()
            };
            if end.height < first_height {
                continue;
            }
            let Some(expected) = commitment(table, end.height) else {
                continue;
            };
            let from = first_height.max(start.height.checked_add(1).ok_or(INVALID)?);
            let lo = usize::try_from(from.checked_sub(first_height).ok_or(INVALID)?)
                .map_err(|_| INVALID)?;
            let hi = usize::try_from(end.height.checked_sub(first_height).ok_or(INVALID)?)
                .map_err(|_| INVALID)?;
            let Some(suffix) = headers.get(lo..=hi) else {
                break;
            };
            let Some(first) = suffix.first() else {
                continue;
            };
            if first.header.is_pon() {
                continue;
            }
            let parent = first.header.prev_block;
            if from == start.height + 1 {
                if parent != start.hash {
                    continue;
                }
            } else if !self
                .header_entry(&parent)?
                .is_some_and(|e| e.height == from - 1 && e.authenticated_path())
            {
                continue;
            }
            let mut digest = self.segment_prefix(start, end, parent, from)?;
            for compact in suffix {
                add_header(
                    &mut digest,
                    &compact.block_hash(),
                    compact.header.time,
                    compact.header.bits,
                );
            }
            if format!("{:x}", digest.finalize()) != expected {
                return Err(ChainStateError::CompactSegmentMismatch);
            }
        }
        Ok(())
    }

    pub(super) fn authenticate_compact_headers(
        &self,
        rows: &mut [Row],
        params: &ConsensusParams,
        table: &str,
    ) -> Result<(), ChainStateError> {
        let Some((_, first)) = rows.first() else {
            return Ok(());
        };
        let mut trusted = first.height == 0
            || self
                .header_entry(&first.prev_hash)?
                .is_some_and(|h| h.authenticated_path());
        let mut sealed_through = 0;
        for i in 0..rows.len() {
            let entry = &rows[i].1;
            if entry.is_compact_header()
                && entry.height > sealed_through
                && !entry.authenticated_path()
            {
                if params.network == Network::Mainnet {
                    let interval = params
                        .checkpoints
                        .windows(2)
                        .find(|p| p[0].height < entry.height && p[1].height >= entry.height)
                        .ok_or(INVALID)?;
                    let end = interval[1].height;
                    let first = rows.partition_point(|(_, e)| e.height <= interval[0].height);
                    let last = rows.partition_point(|(_, e)| e.height <= end);
                    self.verify_segment(
                        &interval[0],
                        &interval[1],
                        &rows[first..last],
                        commitment(table, end).ok_or(INVALID)?,
                    )?;
                    sealed_through = end;
                } else {
                    // No trusted digest for custom or test networks. Download
                    // blocks normally, without enabling the script shortcut.
                    trusted = false;
                }
            }
            if trusted {
                rows[i].1.authenticate();
            }
        }
        Ok(())
    }

    /// Old databases do not distinguish peer-supplied compact hashes from
    /// authenticated ancestry. Only unconnected headers are expendable. Keep
    /// every applied block, index and undo record, including on interrupted IBD.
    pub fn prepare_header_sync(&self, params: &ConsensusParams) -> Result<usize, ChainStateError> {
        if params.network != Network::Mainnet {
            return Ok(0);
        }
        let (Some(applied), Some(headers)) = (self.best_block()?, self.best_header()?) else {
            return Ok(0);
        };
        if applied.height >= params.upgrades[UpgradeIndex::Pon as usize].activation_height
            || headers.height <= applied.height
            || self
                .header_entry(&headers.hash)?
                .is_some_and(|e| !e.is_failed() && e.authenticated_path())
        {
            return Ok(0);
        }
        // The pointer always moves in the same durable batch as its rows.
        // A crash resumes at the first unprocessed header, never a missing tip.
        // Bound memory even for a pre-upgrade multi-million-header lead.
        let mut cursor = headers.hash;
        let mut height = headers.height;
        let mut purged = 0;
        while height > applied.height {
            let mut batch = WriteBatch::new();
            let start_height = height;
            while height > applied.height {
                let entry = self
                    .index
                    .get_header(&cursor)?
                    .ok_or(ChainStateError::MissingHeader)?;
                if entry.height != height {
                    return Err(ChainStateError::CorruptIndex(
                        "legacy header height mismatch",
                    ));
                }
                // Remember failed headers so they stay rejected. Walk past
                // them even on a chunk boundary, so best_header is never
                // advanced to a failed row during interrupted migration.
                if !entry.is_failed() {
                    if entry.authenticated_path()
                        || entry.has_block()
                        || start_height - height >= 8192
                    {
                        break;
                    }
                    self.index.delete_header(&mut batch, &cursor);
                    batch.delete(Column::BlockHeader, cursor.to_vec());
                    purged += 1;
                }
                cursor = entry.prev_hash;
                height -= 1;
            }
            if height == start_height {
                break;
            }
            if height == applied.height {
                cursor = applied.hash;
            }
            if self.index.get_header(&cursor)?.is_none() {
                return Err(ChainStateError::MissingHeader);
            }
            self.index.set_best_header(&mut batch, &cursor);
            self.commit_batch(batch)?;
        }
        Ok(purged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_storage::memory::MemoryStore;

    #[test]
    fn commitments_cover_every_mainnet_pow_interval() {
        let params = fluxd_consensus::consensus_params(Network::Mainnet);
        let pon = params.upgrades[UpgradeIndex::Pon as usize].activation_height;
        let mut count = 0;
        for pair in params
            .checkpoints
            .windows(2)
            .take_while(|p| p[0].height < pon)
        {
            let value = commitment(SEGMENTS, pair[1].height).expect("missing interval");
            assert_eq!(value.len(), 64);
            assert!(value.bytes().all(|b| b.is_ascii_hexdigit()));
            count += 1;
        }
        assert_eq!(SEGMENTS.lines().count(), count);
    }

    #[test]
    fn compact_segments_bind_the_entire_path_even_on_resume() {
        let dir = tempfile::tempdir().unwrap();
        let chain = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path(), 10000).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10000).unwrap(),
        );
        let start = Checkpoint {
            height: 0,
            hash: [0; 32],
        };
        let end = Checkpoint {
            height: 3,
            hash: [3; 32],
        };
        let mut rows: Vec<_> = (1u8..=3)
            .map(|n| {
                (
                    [n; 32],
                    HeaderEntry {
                        prev_hash: [n - 1; 32],
                        height: n as i32,
                        skip_hash: [0; 32],
                        chainwork: [0; 32],
                        time: 10 + n as u32,
                        bits: 123,
                        status: status_with_compact_header(status_with_header(0)),
                    },
                )
            })
            .collect();
        // Independent fixed vector generated with scripts/check_compact_segments.py's framing.
        let expected = "deb8d1143e77bc0f1bc2c103bd57485f9b20a04169dc288122ddd54c6b5f9ad0";
        chain.verify_segment(&start, &end, &rows, expected).unwrap();
        let mut batch = WriteBatch::new();
        chain.index.put_header(&mut batch, &rows[0].0, &rows[0].1);
        chain.commit_batch(batch).unwrap();
        chain
            .verify_segment(&start, &end, &rows[1..], expected)
            .unwrap();
        assert!(chain
            .verify_segment(&start, &end, &rows[..2], expected)
            .is_err());
        rows[1].1.time += 1;
        assert!(chain.verify_segment(&start, &end, &rows, expected).is_err());
        rows[1].1.time -= 1;
        rows[1].1.bits += 1;
        assert!(chain.verify_segment(&start, &end, &rows, expected).is_err());
        rows[1].1.bits -= 1;
        rows[1].0 = [9; 32];
        rows[2].1.prev_hash = rows[1].0;
        assert!(chain.verify_segment(&start, &end, &rows, expected).is_err());
    }

    // Independently computed from the little-endian records in fixture().
    const TABLE:&str = "3 bbd99bb1cb3bd541e872aedb9b9803ac471b1b88aefe44bada10ac151bc3708d\n6 3133f07b231fb8d8c89d1e54652c66443a33fa64fa28b3841fe1a51273817b5c\n";

    fn fixture() -> (
        tempfile::TempDir,
        ChainState<MemoryStore>,
        ConsensusParams,
        Vec<CompactBlockHeader>,
    ) {
        use fluxd_primitives::block::{BlockHeader, CURRENT_VERSION};
        let dir = tempfile::tempdir().unwrap();
        let chain = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path(), 10000).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10000).unwrap(),
        );
        // Regtest difficulty settings, mainnet compact transport selection.
        let mut params = fluxd_consensus::consensus_params(Network::Regtest);
        params.network = Network::Mainnet;
        params.upgrades[UpgradeIndex::Pon as usize].activation_height = 20000;
        let headers: Vec<_> = (0..=6u8)
            .map(|n| CompactBlockHeader {
                header: BlockHeader {
                    version: CURRENT_VERSION,
                    prev_block: [n; 32],
                    merkle_root: [13; 32],
                    final_sapling_root: [0; 32],
                    time: 1_700_000_000 + 120 * u32::from(n),
                    bits: 0x200f_0f0f,
                    nonce: [n; 32],
                    solution: Vec::new(),
                    nodes_collateral: OutPoint::null(),
                    block_sig: Vec::new(),
                },
                hash_block: [n + 1; 32],
            })
            .collect();
        params.hash_genesis_block = headers[0].block_hash();
        params.checkpoints = [0, 3, 6]
            .map(|i| Checkpoint {
                height: i as i32,
                hash: headers[i].block_hash(),
            })
            .to_vec();
        (dir, chain, params, headers)
    }

    #[test]
    fn two_intervals_are_published_only_after_both_match() {
        let (_dir, cs, params, headers) = fixture();
        let mut changed = headers.clone();
        changed[4].hash_block = [42; 32];
        changed[5].header.prev_block = [42; 32];
        assert!(matches!(
            cs.check_source_with_table(&changed, 0, &params, TABLE),
            Err(ChainStateError::CompactSegmentMismatch)
        ));
        let mut batch = WriteBatch::new();
        let err = cs
            .insert_compact_with_table(&changed, &params, &mut batch, TABLE)
            .unwrap_err();
        assert!(
            matches!(err, ChainStateError::CompactSegmentMismatch),
            "{err}"
        );
        assert_eq!(err.failure_class(), BlockFailureClass::NonCommitted);
        assert!(batch.is_empty());
        assert!(cs.best_header().unwrap().is_none());
        cs.check_source_with_table(&headers, 0, &params, TABLE)
            .unwrap();
        let rows = cs
            .insert_compact_with_table(&headers, &params, &mut batch, TABLE)
            .unwrap();
        assert!(rows.iter().all(|(_, e)| e.authenticated_path()));
        cs.commit_batch(batch).unwrap();
        for (hash, entry) in rows {
            assert!(cs
                .is_checkpoint_ancestor(&hash, entry.height, &params)
                .unwrap());
        }
    }

    #[test]
    fn interrupted_interval_checks_prefix_and_only_attributes_trusted_mismatches() {
        for authenticated in [false, true] {
            let (_dir, cs, params, headers) = fixture();
            let mut batch = WriteBatch::new();
            cs.insert_compact_with_table(&headers[..=3], &params, &mut batch, TABLE)
                .unwrap();
            let hash = headers[4].block_hash();
            let mut entry = HeaderEntry {
                prev_hash: headers[3].block_hash(),
                skip_hash: params.hash_genesis_block,
                height: 4,
                time: headers[4].header.time,
                bits: headers[4].header.bits,
                chainwork: [1; 32],
                status: status_with_header(0),
            };
            if authenticated {
                entry.authenticate();
            }
            cs.index.put_header(&mut batch, &hash, &entry);
            cs.index.set_best_header(&mut batch, &hash);
            cs.commit_batch(batch).unwrap();
            let mut bad = headers[5..].to_vec();
            bad[0].hash_block = [33; 32];
            bad[1].header.prev_block = [33; 32];
            assert_eq!(
                matches!(
                    cs.check_source_with_table(&bad, 5, &params, TABLE),
                    Err(ChainStateError::CompactSegmentMismatch)
                ),
                authenticated
            );
            let mut batch = WriteBatch::new();
            assert!(matches!(
                cs.insert_compact_with_table(&bad, &params, &mut batch, TABLE),
                Err(ChainStateError::CompactSegmentMismatch)
            ));
            assert!(batch.is_empty());
            let rows = cs
                .insert_compact_with_table(&headers[5..], &params, &mut batch, TABLE)
                .unwrap();
            assert!(rows
                .iter()
                .all(|(_, e)| e.authenticated_path() == authenticated));
            cs.commit_batch(batch).unwrap();
            assert_eq!(
                cs.is_checkpoint_ancestor(&headers[6].block_hash(), 6, &params)
                    .unwrap(),
                authenticated
            );
        }
    }

    #[test]
    fn legacy_migration_chunks_mixed_headers_preserving_applied_data_and_restarts() {
        let (_dir, cs, params, _) = fixture();
        let mut batch = WriteBatch::new();
        let key = |h: u32| {
            let mut a = [0; 32];
            a[..4].copy_from_slice(&(h + 1).to_le_bytes());
            a
        };
        let hash = key(2);
        for h in 0..=8200u32 {
            let status = if h <= 2 {
                status_with_block(status_with_header(0))
            } else if h == 8 || h == 5 {
                // Failed rows exactly at the 8192-row boundary and in
                // the middle of the remaining unauthenticated prefix.
                status_with_failed(status_with_header(0))
            } else if h % 2 == 0 {
                status_with_compact_header(status_with_header(0))
            } else {
                status_with_header(0)
            };
            cs.index.put_header(
                &mut batch,
                &key(h),
                &HeaderEntry {
                    prev_hash: if h == 0 { [0; 32] } else { key(h - 1) },
                    skip_hash: [0; 32],
                    height: h as i32,
                    time: 1_700_000_000 + 120 * h,
                    bits: 0x200f_0f0f,
                    chainwork: [1; 32],
                    status,
                },
            );
            batch.put(Column::BlockHeader, key(h), b"header".to_vec());
        }
        cs.index.set_best_block(&mut batch, &hash);
        cs.index.set_height_hash(&mut batch, 2, &hash);
        cs.index.set_best_header(&mut batch, &key(8200));
        batch.put(Column::BlockUndo, hash, b"applied undo".to_vec());
        cs.commit_batch(batch).unwrap();
        assert!(cs.header_entry(&key(3)).unwrap().is_some());
        assert_eq!(cs.prepare_header_sync(&params).unwrap(), 8196);
        for h in [5, 8] {
            assert!(cs.header_entry(&key(h)).unwrap().unwrap().is_failed());
        }
        assert_eq!(cs.best_block().unwrap().unwrap().hash, hash);
        assert_eq!(cs.best_header().unwrap().unwrap().hash, hash);
        assert!(cs.header_entry(&hash).unwrap().unwrap().has_block());
        assert_eq!(cs.index.height_hash(2).unwrap(), Some(hash));
        assert_eq!(
            cs.store().get(Column::BlockUndo, &hash).unwrap().unwrap(),
            b"applied undo"
        );
        for h in [3, 4, 8192, 8200] {
            assert!(cs.header_entry(&key(h)).unwrap().is_none());
            assert!(cs
                .store()
                .get(Column::BlockHeader, &key(h))
                .unwrap()
                .is_none());
        }
        assert_eq!(cs.prepare_header_sync(&params).unwrap(), 0);
    }
}
