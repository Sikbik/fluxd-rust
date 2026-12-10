//! BIP 152 compact block wire encoding and reconstruction matching C++ `fluxd` v9.1.0.

use std::collections::HashMap;

use fluxd_consensus::constants::MAX_BLOCK_SIZE;
use fluxd_consensus::Hash256;

use crate::block::{Block, BlockDecodeError, BlockHeader};
use crate::encoding::{DecodeError, Decoder, Encoder};
use crate::hash::sha256;
use crate::transaction::{Transaction, TransactionEncodeError};

const SHORT_TXID_MASK: u64 = 0xffff_ffff_ffff;

/// Specialized SipHash-2-4 over a 32-byte `Hash256` matching C++ `SipHashUint256`.
pub fn siphash24_uint256(k0: u64, k1: u64, val: &Hash256) -> u64 {
    #[inline]
    fn sipround(v0: &mut u64, v1: &mut u64, v2: &mut u64, v3: &mut u64) {
        *v0 = v0.wrapping_add(*v1);
        *v1 = v1.rotate_left(13);
        *v1 ^= *v0;
        *v0 = v0.rotate_left(32);
        *v2 = v2.wrapping_add(*v3);
        *v3 = v3.rotate_left(16);
        *v3 ^= *v2;
        *v0 = v0.wrapping_add(*v3);
        *v3 = v3.rotate_left(21);
        *v3 ^= *v0;
        *v2 = v2.wrapping_add(*v1);
        *v1 = v1.rotate_left(17);
        *v1 ^= *v2;
        *v2 = v2.rotate_left(32);
    }

    let d0 = u64::from_le_bytes(val[0..8].try_into().expect("8 bytes"));
    let d1 = u64::from_le_bytes(val[8..16].try_into().expect("8 bytes"));
    let d2 = u64::from_le_bytes(val[16..24].try_into().expect("8 bytes"));
    let d3 = u64::from_le_bytes(val[24..32].try_into().expect("8 bytes"));

    let mut v0 = 0x736f_6d65_7073_6575u64 ^ k0;
    let mut v1 = 0x646f_7261_6e64_6f6du64 ^ k1;
    let mut v2 = 0x6c79_6765_6e65_7261u64 ^ k0;
    let mut v3 = 0x7465_6462_7974_6573u64 ^ k1 ^ d0;

    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= d0;

    v3 ^= d1;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= d1;

    v3 ^= d2;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= d2;

    v3 ^= d3;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= d3;

    let tail = 4u64 << 59; // 32 bytes << 56
    v3 ^= tail;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= tail;

    v2 ^= 0xff;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^ v1 ^ v2 ^ v3
}

#[derive(Clone, Debug)]
pub struct PrefilledTransaction {
    /// Differentially encoded index offset from previous prefilled transaction.
    pub index: u16,
    pub tx: Transaction,
}

#[derive(Clone, Debug)]
pub struct CompactBlock {
    pub header: BlockHeader,
    pub nonce: u64,
    pub short_txids: Vec<u64>,
    pub prefilled_txn: Vec<PrefilledTransaction>,
}

impl CompactBlock {
    pub fn from_block(block: &Block, nonce: u64) -> Result<Self, TransactionEncodeError> {
        let mut prefilled_txn = Vec::new();
        let mut short_txids = Vec::with_capacity(block.transactions.len().saturating_sub(1));
        if let Some(coinbase) = block.transactions.first() {
            prefilled_txn.push(PrefilledTransaction {
                index: 0,
                tx: coinbase.clone(),
            });
        }
        let (k0, k1) = short_txid_keys(&block.header, nonce);
        for tx in block.transactions.iter().skip(1) {
            let txid = tx.txid()?;
            short_txids.push(siphash24_uint256(k0, k1, &txid) & SHORT_TXID_MASK);
        }
        Ok(Self {
            header: block.header.clone(),
            nonce,
            short_txids,
            prefilled_txn,
        })
    }

    pub fn block_tx_count(&self) -> usize {
        self.short_txids
            .len()
            .saturating_add(self.prefilled_txn.len())
    }

    pub fn short_id_keys(&self) -> (u64, u64) {
        short_txid_keys(&self.header, self.nonce)
    }

    pub fn short_id(&self, txid: &Hash256) -> u64 {
        let (k0, k1) = self.short_id_keys();
        siphash24_uint256(k0, k1, txid) & SHORT_TXID_MASK
    }

    /// Encodes `CBlockHeaderAndShortTxIDs` matching C++ `fluxd` v9.1.0 wire format.
    ///
    /// Note: C++ `src/blockencodings.h` serializes each short txid as `u64 lsb` (lower 32 bits
    /// zero-extended to 8 bytes LE) followed by `u16 msb` (upper 16 bits, 2 bytes LE).
    pub fn consensus_encode(&self) -> Result<Vec<u8>, TransactionEncodeError> {
        let mut encoder = Encoder::new();
        encoder.write_bytes(&self.header.consensus_encode());
        encoder.write_u64_le(self.nonce);
        encoder.write_varint(self.short_txids.len() as u64);
        for &sid in &self.short_txids {
            let lsb: u64 = sid & 0xffff_ffff;
            let msb: u16 = ((sid >> 32) & 0xffff) as u16;
            encoder.write_u64_le(lsb);
            encoder.write_u16_le(msb);
        }
        encoder.write_varint(self.prefilled_txn.len() as u64);
        for pre in &self.prefilled_txn {
            encoder.write_varint(u64::from(pre.index));
            encoder.write_bytes(&pre.tx.consensus_encode()?);
        }
        Ok(encoder.into_inner())
    }

    pub fn consensus_decode(bytes: &[u8]) -> Result<Self, BlockDecodeError> {
        let mut decoder = Decoder::new(bytes);
        let header = BlockHeader::consensus_decode_from(&mut decoder, true)?;
        let nonce = decoder.read_u64_le()?;

        let short_len = decoder.read_varint()?;
        if short_len > u64::from(u16::MAX) {
            return Err(BlockDecodeError::Decode(DecodeError::SizeTooLarge));
        }
        let short_len = short_len as usize;
        let mut short_txids = Vec::with_capacity(decoder.bounded_capacity(short_len, 10));
        for _ in 0..short_len {
            let lsb = decoder.read_u64_le()?;
            let msb = decoder.read_u16_le()?;
            short_txids.push((u64::from(msb) << 32) | (lsb & 0xffff_ffff));
        }

        let pre_len = decoder.read_varint()?;
        if pre_len > u64::from(u16::MAX) {
            return Err(BlockDecodeError::Decode(DecodeError::SizeTooLarge));
        }
        let pre_len = pre_len as usize;
        let mut prefilled_txn = Vec::with_capacity(decoder.bounded_capacity(pre_len, 11));
        for _ in 0..pre_len {
            let raw_idx = decoder.read_varint()?;
            let index = u16::try_from(raw_idx)
                .map_err(|_| BlockDecodeError::Decode(DecodeError::SizeTooLarge))?;
            let tx = Transaction::decode_from(&mut decoder, true)?;
            prefilled_txn.push(PrefilledTransaction { index, tx });
        }

        if !decoder.is_empty() {
            return Err(BlockDecodeError::Decode(DecodeError::TrailingBytes));
        }

        Ok(Self {
            header,
            nonce,
            short_txids,
            prefilled_txn,
        })
    }
}

fn short_txid_keys(header: &BlockHeader, nonce: u64) -> (u64, u64) {
    let mut preimage = header.consensus_encode();
    preimage.extend_from_slice(&nonce.to_le_bytes());
    let digest = sha256(&preimage);
    let k0 = u64::from_le_bytes(digest[0..8].try_into().expect("8 bytes"));
    let k1 = u64::from_le_bytes(digest[8..16].try_into().expect("8 bytes"));
    (k0, k1)
}

/// Request for missing transactions (`getblocktxn`) matching C++ `fluxd` v9.1.0.
///
/// Note: C++ `fluxd` stores absolute `uint16_t` block transaction indices on the wire.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockTransactionsRequest {
    pub block_hash: Hash256,
    pub indexes: Vec<u16>,
}

impl BlockTransactionsRequest {
    pub fn consensus_encode(&self) -> Vec<u8> {
        let mut encoder = Encoder::new();
        encoder.write_hash_le(&self.block_hash);
        encoder.write_varint(self.indexes.len() as u64);
        for &idx in &self.indexes {
            encoder.write_varint(u64::from(idx));
        }
        encoder.into_inner()
    }

    pub fn consensus_decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let block_hash = decoder.read_hash_le()?;
        let len = decoder.read_varint()?;
        if len > u64::from(u16::MAX) {
            return Err(DecodeError::SizeTooLarge);
        }
        let len = len as usize;
        let mut indexes = Vec::with_capacity(decoder.bounded_capacity(len, 1));
        for _ in 0..len {
            let idx = decoder.read_varint()?;
            let idx = u16::try_from(idx).map_err(|_| DecodeError::SizeTooLarge)?;
            indexes.push(idx);
        }
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(Self {
            block_hash,
            indexes,
        })
    }
}

/// Response carrying missing transactions (`blocktxn`).
#[derive(Clone, Debug)]
pub struct BlockTransactions {
    pub block_hash: Hash256,
    pub txn: Vec<Transaction>,
}

impl BlockTransactions {
    pub fn consensus_encode(&self) -> Result<Vec<u8>, TransactionEncodeError> {
        let mut encoder = Encoder::new();
        encoder.write_hash_le(&self.block_hash);
        encoder.write_varint(self.txn.len() as u64);
        for tx in &self.txn {
            encoder.write_bytes(&tx.consensus_encode()?);
        }
        Ok(encoder.into_inner())
    }

    pub fn consensus_decode(bytes: &[u8]) -> Result<Self, BlockDecodeError> {
        let mut decoder = Decoder::new(bytes);
        let block_hash = decoder.read_hash_le()?;
        let len = decoder.read_varint()?;
        if len > u64::from(u16::MAX) {
            return Err(BlockDecodeError::Decode(DecodeError::SizeTooLarge));
        }
        let len = len as usize;
        let mut txn = Vec::with_capacity(decoder.bounded_capacity(len, 10));
        for _ in 0..len {
            txn.push(Transaction::decode_from(&mut decoder, true)?);
        }
        if !decoder.is_empty() {
            return Err(BlockDecodeError::Decode(DecodeError::TrailingBytes));
        }
        Ok(Self { block_hash, txn })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompactBlockStatus {
    Complete,
    MissingTransactions,
    Invalid,
    CollisionFallback,
}

/// In-progress compact block reconstruction state.
#[derive(Clone, Debug)]
pub struct PartiallyDownloadedBlock {
    pub header: BlockHeader,
    txn_available: Vec<Option<Transaction>>,
    pub prefilled_count: usize,
    pub mempool_count: usize,
}

impl PartiallyDownloadedBlock {
    pub fn init_from_compact<'a, I>(
        cmpct: &CompactBlock,
        mempool_txs: I,
    ) -> Result<(Self, CompactBlockStatus), CompactBlockStatus>
    where
        I: IntoIterator<Item = (&'a Hash256, &'a Transaction)>,
    {
        let total = cmpct.block_tx_count();
        if total == 0 || total > (MAX_BLOCK_SIZE as usize) / 100 {
            return Err(CompactBlockStatus::Invalid);
        }
        let mut txn_available: Vec<Option<Transaction>> = vec![None; total];
        let mut last_prefilled: i32 = -1;
        for (i, pre) in cmpct.prefilled_txn.iter().enumerate() {
            last_prefilled = last_prefilled
                .checked_add(i32::from(pre.index))
                .and_then(|v| v.checked_add(1))
                .ok_or(CompactBlockStatus::Invalid)?;
            if last_prefilled < 0 || last_prefilled > i32::from(u16::MAX) {
                return Err(CompactBlockStatus::Invalid);
            }
            let pos = last_prefilled as usize;
            if pos > cmpct.short_txids.len() + i || pos >= total {
                return Err(CompactBlockStatus::Invalid);
            }
            txn_available[pos] = Some(pre.tx.clone());
        }

        let mut short_to_pos: HashMap<u64, usize> = HashMap::with_capacity(cmpct.short_txids.len());
        let mut offset = 0usize;
        for (i, &sid) in cmpct.short_txids.iter().enumerate() {
            while i + offset < total && txn_available[i + offset].is_some() {
                offset += 1;
            }
            let pos = i + offset;
            if pos >= total {
                return Err(CompactBlockStatus::Invalid);
            }
            if short_to_pos.insert(sid, pos).is_some() {
                return Err(CompactBlockStatus::CollisionFallback);
            }
        }

        let (k0, k1) = cmpct.short_id_keys();
        let mut matched: Vec<bool> = vec![false; total];
        let mut collided: Vec<bool> = vec![false; total];
        let mut mempool_count = 0usize;
        for (txid, tx) in mempool_txs {
            let sid = siphash24_uint256(k0, k1, txid) & SHORT_TXID_MASK;
            if let Some(&pos) = short_to_pos.get(&sid) {
                if collided[pos] {
                    continue;
                }
                if !matched[pos] {
                    txn_available[pos] = Some(tx.clone());
                    matched[pos] = true;
                    mempool_count += 1;
                } else {
                    // Mempool short-id collision: clear and request full tx via getblocktxn.
                    txn_available[pos] = None;
                    collided[pos] = true;
                    mempool_count = mempool_count.saturating_sub(1);
                }
            }
        }

        let missing = txn_available.iter().filter(|slot| slot.is_none()).count();
        let status = if missing == 0 {
            CompactBlockStatus::Complete
        } else {
            CompactBlockStatus::MissingTransactions
        };
        Ok((
            Self {
                header: cmpct.header.clone(),
                txn_available,
                prefilled_count: cmpct.prefilled_txn.len(),
                mempool_count,
            },
            status,
        ))
    }

    pub fn missing_indexes(&self) -> Vec<u16> {
        self.txn_available
            .iter()
            .enumerate()
            .filter_map(|(idx, slot)| {
                if slot.is_none() {
                    u16::try_from(idx).ok()
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn fill_block(self, missing_txs: Vec<Transaction>) -> Result<Block, CompactBlockStatus> {
        let mut transactions = Vec::with_capacity(self.txn_available.len());
        let mut missing_iter = missing_txs.into_iter();
        for slot in self.txn_available {
            match slot {
                Some(tx) => transactions.push(tx),
                None => match missing_iter.next() {
                    Some(tx) => transactions.push(tx),
                    None => return Err(CompactBlockStatus::MissingTransactions),
                },
            }
        }
        if missing_iter.next().is_some() {
            return Err(CompactBlockStatus::Invalid);
        }
        Ok(Block {
            header: self.header,
            transactions,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{CompactBlockHeader, CURRENT_VERSION, PON_VERSION};
    use crate::outpoint::OutPoint;
    use crate::transaction::{TxIn, TxOut};

    fn dummy_tx(tag: u8) -> Transaction {
        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [tag; 32],
                    index: 0,
                },
                script_sig: vec![tag, tag],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 1000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        }
    }

    #[test]
    fn compact_block_header_roundtrip_pow_and_pon() {
        let pow_header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0x11; 32],
            merkle_root: [0x22; 32],
            final_sapling_root: [0x33; 32],
            time: 1_700_000_000,
            bits: 0x1d00_ffff,
            nonce: [0x44; 32],
            solution: vec![0x55; 1344],
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let pow_hash = pow_header.hash();
        let compact_pow = CompactBlockHeader::from_header(pow_header.clone());
        let encoded_pow = compact_pow.consensus_encode();
        // 4 + 32*3 + 4 + 4 + 32 + 32 = 172 bytes (saves >1344 bytes vs full PoW header)
        assert_eq!(encoded_pow.len(), 172);
        let decoded_pow = CompactBlockHeader::consensus_decode(&encoded_pow).expect("decode pow");
        assert_eq!(decoded_pow.block_hash(), pow_hash);
        assert!(decoded_pow.header.solution.is_empty());

        let pon_header = BlockHeader {
            version: PON_VERSION,
            prev_block: [0xaa; 32],
            merkle_root: [0xbb; 32],
            final_sapling_root: [0xcc; 32],
            time: 1_750_000_000,
            bits: 0,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [0xdd; 32],
                index: 1,
            },
            block_sig: vec![0x30; 70],
        };
        let pon_hash = pon_header.hash();
        let compact_pon = CompactBlockHeader::from_header(pon_header.clone());
        let encoded_pon = compact_pon.consensus_encode();
        let decoded_pon = CompactBlockHeader::consensus_decode(&encoded_pon).expect("decode pon");
        assert_eq!(decoded_pon.block_hash(), pon_hash);
        assert_eq!(decoded_pon.header, pon_header);
    }

    #[test]
    fn compact_block_encode_decode_and_reconstruct() {
        let header = BlockHeader {
            version: PON_VERSION,
            prev_block: [0x11; 32],
            merkle_root: [0x22; 32],
            final_sapling_root: [0x33; 32],
            time: 1_750_000_000,
            bits: 0,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [0x44; 32],
                index: 0,
            },
            block_sig: vec![0x30; 64],
        };
        let tx0 = dummy_tx(0);
        let tx1 = dummy_tx(1);
        let tx2 = dummy_tx(2);
        let block = Block {
            header,
            transactions: vec![tx0.clone(), tx1.clone(), tx2.clone()],
        };

        let cmpct = CompactBlock::from_block(&block, 0x0102_0304_0506_0708).expect("from_block");
        let wire = cmpct.consensus_encode().expect("encode");
        let decoded = CompactBlock::consensus_decode(&wire).expect("decode");
        assert_eq!(decoded.short_txids, cmpct.short_txids);
        assert_eq!(decoded.prefilled_txn.len(), 1);
        assert_eq!(decoded.block_tx_count(), 3);

        // Reconstruct with tx1 in mempool and tx2 missing.
        let tx1_id = tx1.txid().expect("tx1 id");
        let (partial, status) =
            PartiallyDownloadedBlock::init_from_compact(&decoded, [(&tx1_id, &tx1)])
                .expect("init partial");
        assert_eq!(status, CompactBlockStatus::MissingTransactions);
        assert_eq!(partial.missing_indexes(), vec![2]);

        let req = BlockTransactionsRequest {
            block_hash: decoded.header.hash(),
            indexes: partial.missing_indexes(),
        };
        let req_dec =
            BlockTransactionsRequest::consensus_decode(&req.consensus_encode()).expect("req dec");
        assert_eq!(req_dec, req);

        let resp = BlockTransactions {
            block_hash: req.block_hash,
            txn: vec![tx2.clone()],
        };
        let resp_dec =
            BlockTransactions::consensus_decode(&resp.consensus_encode().expect("resp enc"))
                .expect("resp dec");
        let full = partial.fill_block(resp_dec.txn).expect("fill block");
        assert_eq!(full.transactions.len(), 3);
        assert_eq!(full.transactions[0].txid().unwrap(), tx0.txid().unwrap());
        assert_eq!(full.transactions[1].txid().unwrap(), tx1.txid().unwrap());
        assert_eq!(full.transactions[2].txid().unwrap(), tx2.txid().unwrap());
    }
}
