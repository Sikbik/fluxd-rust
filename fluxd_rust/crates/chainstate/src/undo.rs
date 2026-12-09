use fluxd_consensus::Hash256;
use fluxd_fluxnode::storage::FluxnodeRecord;
use fluxd_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use fluxd_primitives::outpoint::OutPoint;
use sha2::{Digest, Sha256};

use crate::utxo::UtxoEntry;

const BLOCK_UNDO_VERSION: u8 = 3;
const UNDO_CHECKSUM_LEN: usize = 32;

#[derive(Clone, Debug)]
pub struct SpentOutput {
    pub outpoint: OutPoint,
    pub entry: UtxoEntry,
}

#[derive(Clone, Debug)]
pub struct FluxnodeUndo {
    pub collateral: OutPoint,
    pub prev: Option<FluxnodeRecord>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FluxnodeDelegateUndo {
    pub collateral: OutPoint,
    pub prev: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub struct BlockUndo {
    pub prev_sprout_tree: Vec<u8>,
    pub prev_sapling_tree: Vec<u8>,
    pub spent: Vec<SpentOutput>,
    pub fluxnode: Vec<FluxnodeUndo>,
    pub fluxnode_extra: Vec<FluxnodeUndo>,
    pub fluxnode_delegates: Vec<FluxnodeDelegateUndo>,
}

impl BlockUndo {
    pub fn encode(&self) -> Vec<u8> {
        let mut encoder = Encoder::new();
        encoder.write_u8(BLOCK_UNDO_VERSION);
        encoder.write_var_bytes(&self.prev_sprout_tree);
        encoder.write_var_bytes(&self.prev_sapling_tree);
        encoder.write_u32_le(self.spent.len() as u32);
        for spent in &self.spent {
            spent.outpoint.consensus_encode(&mut encoder);
            encoder.write_var_bytes(&spent.entry.encode());
        }
        encoder.write_u32_le(self.fluxnode.len() as u32);
        for entry in &self.fluxnode {
            entry.collateral.consensus_encode(&mut encoder);
            encoder.write_u8(if entry.prev.is_some() { 1 } else { 0 });
            if let Some(record) = &entry.prev {
                encoder.write_var_bytes(&record.encode());
            }
        }
        encoder.write_u32_le(self.fluxnode_extra.len() as u32);
        for entry in &self.fluxnode_extra {
            entry.collateral.consensus_encode(&mut encoder);
            encoder.write_u8(if entry.prev.is_some() { 1 } else { 0 });
            if let Some(record) = &entry.prev {
                encoder.write_var_bytes(&record.encode());
            }
        }
        encoder.write_u32_le(self.fluxnode_delegates.len() as u32);
        for entry in &self.fluxnode_delegates {
            entry.collateral.consensus_encode(&mut encoder);
            encoder.write_u8(if entry.prev.is_some() { 1 } else { 0 });
            if let Some(bytes) = &entry.prev {
                encoder.write_var_bytes(bytes);
            }
        }
        encoder.into_inner()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let version = decoder.read_u8()?;
        if !(1..=BLOCK_UNDO_VERSION).contains(&version) {
            return Err(DecodeError::InvalidData("unsupported block undo version"));
        }
        let prev_sprout_tree = decoder.read_var_bytes()?;
        let prev_sapling_tree = decoder.read_var_bytes()?;
        let spent_len = decoder.read_u32_le()? as usize;
        let mut spent = Vec::with_capacity(decoder.bounded_capacity(spent_len, 37));
        for _ in 0..spent_len {
            let outpoint = OutPoint::consensus_decode(&mut decoder)?;
            let entry_bytes = decoder.read_var_bytes()?;
            let entry = UtxoEntry::decode(&entry_bytes)
                .map_err(|_| DecodeError::InvalidData("invalid utxo entry in undo"))?;
            spent.push(SpentOutput { outpoint, entry });
        }
        let flux_len = decoder.read_u32_le()? as usize;
        let mut fluxnode = Vec::with_capacity(decoder.bounded_capacity(flux_len, 37));
        for _ in 0..flux_len {
            let collateral = OutPoint::consensus_decode(&mut decoder)?;
            let has_prev = decoder.read_u8()? != 0;
            let prev = if has_prev {
                let record_bytes = decoder.read_var_bytes()?;
                Some(
                    FluxnodeRecord::decode(&record_bytes)
                        .map_err(|_| DecodeError::InvalidData("invalid fluxnode record in undo"))?,
                )
            } else {
                None
            };
            fluxnode.push(FluxnodeUndo { collateral, prev });
        }
        let fluxnode_extra = if version == 1 {
            Vec::new()
        } else {
            let extra_len = decoder.read_u32_le()? as usize;
            let mut extra = Vec::with_capacity(decoder.bounded_capacity(extra_len, 37));
            for _ in 0..extra_len {
                let collateral = OutPoint::consensus_decode(&mut decoder)?;
                let has_prev = decoder.read_u8()? != 0;
                let prev =
                    if has_prev {
                        let record_bytes = decoder.read_var_bytes()?;
                        Some(FluxnodeRecord::decode(&record_bytes).map_err(|_| {
                            DecodeError::InvalidData("invalid fluxnode record in undo")
                        })?)
                    } else {
                        None
                    };
                extra.push(FluxnodeUndo { collateral, prev });
            }
            extra
        };
        let fluxnode_delegates = if version < 3 {
            Vec::new()
        } else {
            let del_len = decoder.read_u32_le()? as usize;
            let mut delegates = Vec::with_capacity(decoder.bounded_capacity(del_len, 37));
            for _ in 0..del_len {
                let collateral = OutPoint::consensus_decode(&mut decoder)?;
                let has_prev = decoder.read_u8()? != 0;
                let prev = if has_prev {
                    Some(decoder.read_var_bytes()?)
                } else {
                    None
                };
                delegates.push(FluxnodeDelegateUndo { collateral, prev });
            }
            delegates
        };
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(Self {
            prev_sprout_tree,
            prev_sapling_tree,
            spent,
            fluxnode,
            fluxnode_extra,
            fluxnode_delegates,
        })
    }

    /// Encodes the undo payload followed by a 32-byte double-SHA256 checksum bound
    /// to `prev_block_hash` (matching C++ `UndoWriteToDisk`).
    pub fn encode_with_checksum(&self, prev_block_hash: &Hash256) -> Vec<u8> {
        let mut out = self.encode();
        let checksum = undo_checksum(prev_block_hash, &out);
        out.extend_from_slice(&checksum);
        out
    }

    /// Verifies the trailing 32-byte double-SHA256 checksum bound to `prev_block_hash`
    /// and decodes the undo payload (matching C++ `UndoReadFromDisk`).
    pub fn decode_with_checksum(
        bytes: &[u8],
        prev_block_hash: &Hash256,
    ) -> Result<Self, DecodeError> {
        if bytes.len() < UNDO_CHECKSUM_LEN {
            return Err(DecodeError::UnexpectedEof);
        }
        let split = bytes.len() - UNDO_CHECKSUM_LEN;
        let (payload, checksum) = bytes.split_at(split);
        let expected = undo_checksum(prev_block_hash, payload);
        if checksum != expected {
            return Err(DecodeError::InvalidData("block undo checksum mismatch"));
        }
        Self::decode(payload)
    }
}

fn undo_checksum(prev_block_hash: &Hash256, payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(prev_block_hash);
    hasher.update(payload);
    let first = hasher.finalize();
    let second = Sha256::digest(first);
    let mut out = [0u8; 32];
    out.copy_from_slice(&second);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_undo_counts_fail_without_oom() {
        // Version 3, empty sprout/sapling trees, spent_len = u32::MAX
        let bytes = [BLOCK_UNDO_VERSION, 0, 0, 0xff, 0xff, 0xff, 0xff];
        assert!(BlockUndo::decode(&bytes).is_err());

        // Version 3, 0 spent, flux_len = u32::MAX
        let bytes2 = [
            BLOCK_UNDO_VERSION,
            0,
            0,
            0,
            0,
            0,
            0,
            0xff,
            0xff,
            0xff,
            0xff,
        ];
        assert!(BlockUndo::decode(&bytes2).is_err());

        // Version 3, 0 spent, 0 flux, extra_len = u32::MAX
        let bytes3 = [
            BLOCK_UNDO_VERSION,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0xff,
            0xff,
            0xff,
            0xff,
        ];
        assert!(BlockUndo::decode(&bytes3).is_err());

        // Version 3, 0 spent, 0 flux, 0 extra, del_len = u32::MAX
        let bytes4 = [
            BLOCK_UNDO_VERSION,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0xff,
            0xff,
            0xff,
            0xff,
        ];
        assert!(BlockUndo::decode(&bytes4).is_err());
    }

    #[test]
    fn undo_v3_round_trips_delegate_before_images() {
        let undo = BlockUndo {
            prev_sprout_tree: vec![1, 2],
            prev_sapling_tree: vec![3, 4],
            spent: Vec::new(),
            fluxnode: Vec::new(),
            fluxnode_extra: Vec::new(),
            fluxnode_delegates: vec![
                FluxnodeDelegateUndo {
                    collateral: OutPoint {
                        hash: [0x11; 32],
                        index: 0,
                    },
                    prev: None,
                },
                FluxnodeDelegateUndo {
                    collateral: OutPoint {
                        hash: [0x22; 32],
                        index: 1,
                    },
                    prev: Some(vec![0xaa, 0xbb, 0xcc]),
                },
            ],
        };
        let encoded = undo.encode();
        let decoded = BlockUndo::decode(&encoded).expect("decode v3");
        assert_eq!(decoded.fluxnode_delegates, undo.fluxnode_delegates);
    }

    #[test]
    fn undo_checksum_detects_corruption_and_wrong_parent() {
        let undo = BlockUndo {
            prev_sprout_tree: vec![1, 2, 3],
            prev_sapling_tree: vec![4, 5, 6],
            spent: Vec::new(),
            fluxnode: Vec::new(),
            fluxnode_extra: Vec::new(),
            fluxnode_delegates: Vec::new(),
        };
        let parent_a = [0x11; 32];
        let parent_b = [0x22; 32];
        let mut encoded = undo.encode_with_checksum(&parent_a);
        let decoded = BlockUndo::decode_with_checksum(&encoded, &parent_a).expect("valid");
        assert_eq!(decoded.prev_sprout_tree, vec![1, 2, 3]);

        // Wrong parent hash must fail checksum verification.
        assert!(BlockUndo::decode_with_checksum(&encoded, &parent_b).is_err());

        // Single bit flip in payload must fail checksum verification.
        encoded[0] ^= 0x01;
        assert!(BlockUndo::decode_with_checksum(&encoded, &parent_a).is_err());

        // Truncated record shorter than checksum must fail.
        assert!(BlockUndo::decode_with_checksum(&[0u8; 16], &parent_a).is_err());
    }
}
