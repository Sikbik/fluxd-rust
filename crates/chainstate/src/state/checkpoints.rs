//! A compact PoW header omits its Equihash solution, so its supplied hash
//! cannot prove the link to its parent. Authenticate the complete sequence
//! before publishing it. These digests constrain only the compact transport.
//! Full header and block validation use the ordinary consensus checkpoints.
use super::*;
use fluxd_consensus::params::{Checkpoint, Network};

const SEGMENTS: &str = include_str!("mainnet_segments.txt");
const DOMAIN: &[u8] = b"FluxCompactHeaders/v1\0";
const INVALID: ChainStateError =
    ChainStateError::InvalidHeader("invalid compact checkpoint segment");

type Row = (Hash256, HeaderEntry);

fn commitment(height: i32) -> Option<&'static str> {
    SEGMENTS.lines().find_map(|line| {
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
    fn verify_segment(
        &self,
        start: &Checkpoint,
        end: &Checkpoint,
        suffix: &[Row],
        expected: &str,
    ) -> Result<(), ChainStateError> {
        let (_, first) = suffix.first().ok_or(INVALID)?;
        let mut cursor = first.prev_hash;
        let mut height = first.height.checked_sub(1).ok_or(INVALID)?;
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
        if prev != end.hash
            || next - 1 != end.height
            || format!("{:x}", digest.finalize()) != expected
        {
            return Err(INVALID);
        }
        Ok(())
    }

    pub(super) fn authenticate_compact_headers(
        &self,
        rows: &mut [Row],
        params: &ConsensusParams,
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
                        commitment(end).ok_or(INVALID)?,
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
                .is_some_and(|e| e.authenticated_path())
        {
            return Ok(0);
        }
        self.purge_blockless_compact_chain_and_rewind(&headers.hash, &applied.hash)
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
            let value = commitment(pair[1].height).expect("missing interval");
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
}
