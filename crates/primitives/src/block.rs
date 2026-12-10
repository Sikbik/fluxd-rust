//! Block header and block types.

use fluxd_consensus::Hash256;
use sha2::{Digest, Sha256};

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use crate::outpoint::OutPoint;
use crate::transaction::{Transaction, TransactionDecodeError, TransactionEncodeError};

pub const CURRENT_VERSION: i32 = 4;
pub const PON_VERSION: i32 = 100;
/// Maximum wire byte length accepted when decoding a PON header's `block_sig` field.
/// Matches `fluxd_pon::validation::MAX_EMERGENCY_BLOCK_SIG_SIZE` (512 bytes) so oversized
/// malleable signatures are rejected at decode before block hashing/validation.
pub const MAX_BLOCK_SIG_WIRE_LEN: usize = 512;

fn read_block_sig(decoder: &mut Decoder) -> Result<Vec<u8>, DecodeError> {
    let len = decoder.read_varint()?;
    let len = usize::try_from(len).map_err(|_| DecodeError::SizeTooLarge)?;
    if len > MAX_BLOCK_SIG_WIRE_LEN {
        return Err(DecodeError::InvalidData("block signature too large"));
    }
    decoder.read_bytes(len)
}

#[derive(Clone, Debug, PartialEq)]
pub struct BlockHeader {
    pub version: i32,
    pub prev_block: Hash256,
    pub merkle_root: Hash256,
    pub final_sapling_root: Hash256,
    pub time: u32,
    pub bits: u32,
    pub nonce: Hash256,
    pub solution: Vec<u8>,
    pub nodes_collateral: OutPoint,
    pub block_sig: Vec<u8>,
}

impl BlockHeader {
    pub fn is_pon(&self) -> bool {
        self.version >= PON_VERSION
    }

    pub fn consensus_encode(&self) -> Vec<u8> {
        self.encode_with_mode(true)
    }

    pub fn consensus_encode_for_hash(&self) -> Vec<u8> {
        self.encode_with_mode(false)
    }

    pub fn hash(&self) -> Hash256 {
        // Stream header bytes directly into SHA-256d without heap allocation.
        let mut hasher = Sha256::new();
        hasher.update(self.version.to_le_bytes());
        hasher.update(self.prev_block);
        hasher.update(self.merkle_root);
        hasher.update(self.final_sapling_root);
        hasher.update(self.time.to_le_bytes());
        hasher.update(self.bits.to_le_bytes());

        if self.is_pon() {
            hasher.update(self.nodes_collateral.hash);
            hasher.update(self.nodes_collateral.index.to_le_bytes());
        } else {
            hasher.update(self.nonce);
            let sol_len = self.solution.len() as u64;
            if sol_len < 0xfd {
                hasher.update([sol_len as u8]);
            } else if sol_len <= 0xffff {
                hasher.update([0xfd]);
                hasher.update((sol_len as u16).to_le_bytes());
            } else if sol_len <= 0xffff_ffff {
                hasher.update([0xfe]);
                hasher.update((sol_len as u32).to_le_bytes());
            } else {
                hasher.update([0xff]);
                hasher.update(sol_len.to_le_bytes());
            }
            hasher.update(&self.solution);
        }

        let first = hasher.finalize();
        let second = Sha256::digest(first);
        let mut out = [0u8; 32];
        out.copy_from_slice(&second);
        out
    }

    fn encode_with_mode(&self, include_signature: bool) -> Vec<u8> {
        let cap = if self.is_pon() {
            144 + if include_signature {
                self.block_sig.len() + 3
            } else {
                0
            }
        } else {
            140 + self.solution.len() + 3
        };
        let mut encoder = Encoder::with_capacity(cap);
        encoder.write_i32_le(self.version);
        encoder.write_hash_le(&self.prev_block);
        encoder.write_hash_le(&self.merkle_root);
        encoder.write_hash_le(&self.final_sapling_root);
        encoder.write_u32_le(self.time);
        encoder.write_u32_le(self.bits);

        if self.is_pon() {
            self.nodes_collateral.consensus_encode(&mut encoder);
            if include_signature {
                encoder.write_var_bytes(&self.block_sig);
            }
        } else {
            encoder.write_hash_le(&self.nonce);
            encoder.write_var_bytes(&self.solution);
        }

        encoder.into_inner()
    }

    pub fn consensus_decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let header = Self::consensus_decode_from(&mut decoder, true)?;
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(header)
    }

    /// Decodes ONLY the leading block header from a serialized block payload
    /// without parsing the transactions that follow.
    pub fn consensus_decode_prefix(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let header = Self::consensus_decode_from(&mut decoder, true)?;
        if decoder.is_empty() {
            return Err(DecodeError::UnexpectedEof);
        }
        Ok(header)
    }

    pub fn consensus_decode_for_hash(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let header = Self::consensus_decode_from(&mut decoder, false)?;
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(header)
    }

    pub fn consensus_decode_from(
        decoder: &mut Decoder,
        include_signature: bool,
    ) -> Result<Self, DecodeError> {
        let version = decoder.read_i32_le()?;
        let prev_block = decoder.read_hash_le()?;
        let merkle_root = decoder.read_hash_le()?;
        let final_sapling_root = decoder.read_hash_le()?;
        let time = decoder.read_u32_le()?;
        let bits = decoder.read_u32_le()?;

        if version >= PON_VERSION {
            let nodes_collateral = OutPoint::consensus_decode(decoder)?;
            let block_sig = if include_signature {
                read_block_sig(decoder)?
            } else {
                Vec::new()
            };
            Ok(Self {
                version,
                prev_block,
                merkle_root,
                final_sapling_root,
                time,
                bits,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral,
                block_sig,
            })
        } else {
            let nonce = decoder.read_hash_le()?;
            let solution = decoder.read_var_bytes()?;
            Ok(Self {
                version,
                prev_block,
                merkle_root,
                final_sapling_root,
                time,
                bits,
                nonce,
                solution,
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            })
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompactBlockHeader {
    pub header: BlockHeader,
    /// Actual block hash. For PoW blocks (`version < PON_VERSION`), `header.solution`
    /// is omitted on the wire so the sender provides `hash_block` (verified against checkpoints).
    /// For PON blocks (`version >= PON_VERSION`), `hash_block == header.hash()`.
    pub hash_block: Hash256,
}

impl CompactBlockHeader {
    pub fn from_header(header: BlockHeader) -> Self {
        let hash_block = header.hash();
        Self { header, hash_block }
    }

    pub fn block_hash(&self) -> Hash256 {
        if self.header.is_pon() {
            self.header.hash()
        } else {
            self.hash_block
        }
    }

    pub fn consensus_encode_into(&self, encoder: &mut Encoder) {
        encoder.write_i32_le(self.header.version);
        encoder.write_hash_le(&self.header.prev_block);
        encoder.write_hash_le(&self.header.merkle_root);
        encoder.write_hash_le(&self.header.final_sapling_root);
        encoder.write_u32_le(self.header.time);
        encoder.write_u32_le(self.header.bits);
        if self.header.is_pon() {
            self.header.nodes_collateral.consensus_encode(encoder);
            encoder.write_var_bytes(&self.header.block_sig);
        } else {
            encoder.write_hash_le(&self.header.nonce);
            encoder.write_hash_le(&self.hash_block);
        }
    }

    pub fn consensus_encode(&self) -> Vec<u8> {
        let cap = if self.header.is_pon() {
            144 + self.header.block_sig.len() + 3
        } else {
            172
        };
        let mut encoder = Encoder::with_capacity(cap);
        self.consensus_encode_into(&mut encoder);
        encoder.into_inner()
    }

    pub fn consensus_decode_from(decoder: &mut Decoder) -> Result<Self, DecodeError> {
        let version = decoder.read_i32_le()?;
        let prev_block = decoder.read_hash_le()?;
        let merkle_root = decoder.read_hash_le()?;
        let final_sapling_root = decoder.read_hash_le()?;
        let time = decoder.read_u32_le()?;
        let bits = decoder.read_u32_le()?;

        if version >= PON_VERSION {
            let nodes_collateral = OutPoint::consensus_decode(decoder)?;
            let block_sig = read_block_sig(decoder)?;
            let header = BlockHeader {
                version,
                prev_block,
                merkle_root,
                final_sapling_root,
                time,
                bits,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral,
                block_sig,
            };
            let hash_block = header.hash();
            Ok(Self { header, hash_block })
        } else {
            let nonce = decoder.read_hash_le()?;
            let hash_block = decoder.read_hash_le()?;
            let header = BlockHeader {
                version,
                prev_block,
                merkle_root,
                final_sapling_root,
                time,
                bits,
                nonce,
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            Ok(Self { header, hash_block })
        }
    }

    pub fn consensus_decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let item = Self::consensus_decode_from(&mut decoder)?;
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(item)
    }
}

#[derive(Clone, Debug)]
pub struct Block {
    pub header: BlockHeader,
    pub transactions: Vec<Transaction>,
}

impl Block {
    pub fn consensus_encode(&self) -> Result<Vec<u8>, TransactionEncodeError> {
        let mut encoder = Encoder::new();
        encoder.write_bytes(&self.header.consensus_encode());
        encoder.write_varint(self.transactions.len() as u64);
        for tx in &self.transactions {
            encoder.write_bytes(&tx.consensus_encode()?);
        }
        Ok(encoder.into_inner())
    }

    pub fn consensus_decode(bytes: &[u8]) -> Result<Self, BlockDecodeError> {
        let mut decoder = Decoder::new(bytes);
        let header = BlockHeader::consensus_decode_from(&mut decoder, true)?;
        let count = decoder.read_varint()?;
        let count = usize::try_from(count).map_err(|_| DecodeError::SizeTooLarge)?;
        let mut transactions = Vec::with_capacity(decoder.bounded_capacity(count, 10));
        for _ in 0..count {
            transactions.push(Transaction::decode_from(&mut decoder, true)?);
        }
        if !decoder.is_empty() {
            return Err(BlockDecodeError::Decode(DecodeError::TrailingBytes));
        }
        Ok(Self {
            header,
            transactions,
        })
    }
}

#[derive(Debug)]
pub enum BlockDecodeError {
    Decode(DecodeError),
    Transaction(TransactionDecodeError),
}

impl From<DecodeError> for BlockDecodeError {
    fn from(error: DecodeError) -> Self {
        BlockDecodeError::Decode(error)
    }
}

impl From<TransactionDecodeError> for BlockDecodeError {
    fn from(error: TransactionDecodeError) -> Self {
        BlockDecodeError::Transaction(error)
    }
}

impl std::fmt::Display for BlockDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockDecodeError::Decode(error) => write!(f, "{error}"),
            BlockDecodeError::Transaction(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for BlockDecodeError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256d;

    #[test]
    fn streaming_header_hash_matches_encoded_sha256d() {
        let pow_small = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [1u8; 32],
            merkle_root: [2u8; 32],
            final_sapling_root: [3u8; 32],
            time: 1_700_000_000,
            bits: 0x1d00ffff,
            nonce: [4u8; 32],
            solution: vec![0xab; 32],
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        assert_eq!(
            pow_small.hash(),
            sha256d(&pow_small.consensus_encode_for_hash())
        );

        let pow_large = BlockHeader {
            solution: vec![0xcd; 1_344],
            ..pow_small.clone()
        };
        assert_eq!(
            pow_large.hash(),
            sha256d(&pow_large.consensus_encode_for_hash())
        );

        let pon = BlockHeader {
            version: PON_VERSION,
            nodes_collateral: OutPoint {
                hash: [7u8; 32],
                index: 1,
            },
            block_sig: vec![0x30; 72],
            ..pow_small
        };
        assert_eq!(pon.hash(), sha256d(&pon.consensus_encode_for_hash()));
    }

    #[test]
    fn consensus_decode_prefix_reads_header_without_decoding_transactions() {
        let header = BlockHeader {
            version: PON_VERSION,
            prev_block: [5u8; 32],
            merkle_root: [6u8; 32],
            final_sapling_root: [7u8; 32],
            time: 1_750_000_000,
            bits: 0x1e0ffff0,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [8u8; 32],
                index: 2,
            },
            block_sig: vec![0x30; 64],
        };
        let header_bytes = header.consensus_encode();
        // Header-only buffer without any tx payload must be rejected as truncated.
        assert!(matches!(
            BlockHeader::consensus_decode_prefix(&header_bytes),
            Err(DecodeError::UnexpectedEof)
        ));

        let mut payload = header_bytes;
        payload.extend_from_slice(&[0xff, 0xff, 0xff]); // arbitrary trailing body bytes
        let decoded = BlockHeader::consensus_decode_prefix(&payload).expect("decode prefix");
        assert_eq!(decoded, header);
        assert_eq!(decoded.hash(), header.hash());
    }

    #[test]
    fn block_sig_wire_length_cap_matches_emergency_limit() {
        let mut header = BlockHeader {
            version: PON_VERSION,
            prev_block: [1u8; 32],
            merkle_root: [2u8; 32],
            final_sapling_root: [3u8; 32],
            time: 1_750_000_000,
            bits: 0x1e0ffff0,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [4u8; 32],
                index: 1,
            },
            block_sig: vec![0x30; MAX_BLOCK_SIG_WIRE_LEN],
        };
        let encoded_ok = header.consensus_encode();
        let decoded_ok = BlockHeader::consensus_decode(&encoded_ok).expect("max len sig ok");
        assert_eq!(decoded_ok, header);

        let compact_ok = CompactBlockHeader::from_header(header.clone()).consensus_encode();
        let decoded_compact_ok =
            CompactBlockHeader::consensus_decode(&compact_ok).expect("compact max len sig ok");
        assert_eq!(decoded_compact_ok.header, header);

        // One byte over the cap must fail cleanly at decode for both full and compact headers.
        header.block_sig = vec![0x30; MAX_BLOCK_SIG_WIRE_LEN + 1];
        let encoded_too_big = header.consensus_encode();
        assert_eq!(
            BlockHeader::consensus_decode(&encoded_too_big).unwrap_err(),
            DecodeError::InvalidData("block signature too large")
        );
        let compact_too_big = CompactBlockHeader::from_header(header.clone()).consensus_encode();
        assert_eq!(
            CompactBlockHeader::consensus_decode(&compact_too_big).unwrap_err(),
            DecodeError::InvalidData("block signature too large")
        );

        // Forged huge varint length with no trailing bytes must fail with InvalidData before EOF/OOM.
        let mut forged = header.consensus_encode_for_hash();
        forged.extend_from_slice(&[0xfe, 0x00, 0x00, 0x20, 0x00]); // 2 MiB varint
        assert_eq!(
            BlockHeader::consensus_decode(&forged).unwrap_err(),
            DecodeError::InvalidData("block signature too large")
        );
    }
}
