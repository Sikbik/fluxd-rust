//! BIP 157/158 Golomb-Coded Set (GCS) Compact Block Filters (`basic` filter type).
//!
//! Pure-Rust implementation matching the BIP 158 specification:
//! - SipHash-2-4 keyed by the first 16 bytes of the block hash (`k0`, `k1` little-endian)
//! - FastRange64 mapping into `[0, N * M)` with `P = 19`, `M = 784931`
//! - MSB-first Golomb-Rice coding prefixed with CompactSize `N`
//! - Includes every non-empty, non-`OP_RETURN` output `scriptPubKey` plus spent prevout
//!   `scriptPubKey`s so Neutrino / light clients can sync wallets without downloading full blocks.

use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_primitives::encoding::{Decoder, Encoder};
use fluxd_primitives::hash::sha256d;

/// BIP 157 Basic Filter type byte (`0x00`).
pub const BASIC_FILTER_TYPE: u8 = 0x00;
/// BIP 158 Basic Filter Golomb-Rice parameter `P`.
pub const BASIC_FILTER_P: u8 = 19;
/// BIP 158 Basic Filter false-positive rate inverse `M`.
pub const BASIC_FILTER_M: u64 = 784_931;
/// Byte length of a persisted `Column::BlockFilterHeader` record (`filter_hash || filter_header`).
pub const FILTER_HEADER_RECORD_LEN: usize = 64;
const OP_RETURN: u8 = 0x6a;

/// Pure-Rust standard SipHash-2-4 (matches reference test vectors).
pub fn siphash_2_4(k0: u64, k1: u64, data: &[u8]) -> u64 {
    let mut v0 = 0x736f_6d65_7073_6575u64 ^ k0;
    let mut v1 = 0x646f_7261_6e64_6f6du64 ^ k1;
    let mut v2 = 0x6c79_6765_6e65_7261u64 ^ k0;
    let mut v3 = 0x7465_6462_7974_6573u64 ^ k1;

    #[inline(always)]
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

    let full_blocks = data.len() / 8;
    for chunk in data[..full_blocks * 8].as_chunks::<8>().0 {
        let m = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        v3 ^= m;
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
        v0 ^= m;
    }

    let mut b = ((data.len() as u64) & 0xff) << 56;
    let tail = &data[full_blocks * 8..];
    for (idx, byte) in tail.iter().enumerate() {
        b |= u64::from(*byte) << (idx * 8);
    }

    v3 ^= b;
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    v0 ^= b;

    v2 ^= 0xff;
    for _ in 0..4 {
        sipround(&mut v0, &mut v1, &mut v2, &mut v3);
    }

    v0 ^ v1 ^ v2 ^ v3
}

#[inline]
fn siphash_keys(block_hash: &Hash256) -> (u64, u64) {
    let k0 = u64::from_le_bytes([
        block_hash[0],
        block_hash[1],
        block_hash[2],
        block_hash[3],
        block_hash[4],
        block_hash[5],
        block_hash[6],
        block_hash[7],
    ]);
    let k1 = u64::from_le_bytes([
        block_hash[8],
        block_hash[9],
        block_hash[10],
        block_hash[11],
        block_hash[12],
        block_hash[13],
        block_hash[14],
        block_hash[15],
    ]);
    (k0, k1)
}

#[inline]
fn hash_to_range(element: &[u8], k0: u64, k1: u64, f: u64) -> u64 {
    let h = siphash_2_4(k0, k1, element);
    ((u128::from(h) * u128::from(f)) >> 64) as u64
}

struct BitWriter {
    bytes: Vec<u8>,
    current: u8,
    bits_used: u8,
}

impl BitWriter {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
            current: 0,
            bits_used: 0,
        }
    }

    #[inline]
    fn write_bit(&mut self, one: bool) {
        self.current = (self.current << 1) | u8::from(one);
        self.bits_used += 1;
        if self.bits_used == 8 {
            self.bytes.push(self.current);
            self.current = 0;
            self.bits_used = 0;
        }
    }

    fn write_bits(&mut self, value: u64, count: u8) {
        for shift in (0..count).rev() {
            self.write_bit(((value >> shift) & 1) != 0);
        }
    }

    fn write_golomb_rice(&mut self, delta: u64, p: u8) {
        let q = delta >> p;
        for _ in 0..q {
            self.write_bit(true);
        }
        self.write_bit(false);
        self.write_bits(delta, p);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits_used > 0 {
            self.current <<= 8 - self.bits_used;
            self.bytes.push(self.current);
        }
        self.bytes
    }
}

struct BitReader<'a> {
    bytes: &'a [u8],
    byte_idx: usize,
    bit_offset: u8,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            byte_idx: 0,
            bit_offset: 0,
        }
    }

    #[inline]
    fn read_bit(&mut self) -> Option<bool> {
        if self.byte_idx >= self.bytes.len() {
            return None;
        }
        let bit = ((self.bytes[self.byte_idx] >> (7 - self.bit_offset)) & 1) != 0;
        self.bit_offset += 1;
        if self.bit_offset == 8 {
            self.bit_offset = 0;
            self.byte_idx += 1;
        }
        Some(bit)
    }

    fn read_bits(&mut self, count: u8) -> Option<u64> {
        let mut out = 0u64;
        for _ in 0..count {
            out = (out << 1) | u64::from(self.read_bit()?);
        }
        Some(out)
    }

    fn read_golomb_rice(&mut self, p: u8) -> Option<u64> {
        let mut q = 0u64;
        while self.read_bit()? {
            q = q.checked_add(1)?;
        }
        let r = self.read_bits(p)?;
        (q.checked_shl(u32::from(p)))?.checked_add(r)
    }
}

/// Encoded BIP 158 Basic Compact Block Filter.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BasicBlockFilter {
    /// Serialized GCS filter bytes (`CompactSize(N) || Golomb-Rice bitstream`).
    pub content: Vec<u8>,
    /// Number of unique elements encoded in this filter.
    pub n_elements: u64,
}

/// Builds a BIP 158 basic filter for `block` given the `scriptPubKey`s of spent prevouts.
pub fn build_basic_filter(block: &Block, spent_scripts: &[Vec<u8>]) -> BasicBlockFilter {
    let block_hash = block.header.hash();
    BasicBlockFilter::from_block(&block_hash, block, spent_scripts)
}

/// Computes the BIP 157 chained filter header: `sha256d(filter_hash || prev_header)`.
pub fn compute_filter_header(filter_hash: &Hash256, prev_header: &Hash256) -> Hash256 {
    let mut preimage = [0u8; 64];
    preimage[..32].copy_from_slice(filter_hash);
    preimage[32..].copy_from_slice(prev_header);
    sha256d(&preimage)
}

/// Encodes `(filter_hash, filter_header)` into the 64-byte `Column::BlockFilterHeader` value.
pub fn encode_filter_header_record(
    filter_hash: &Hash256,
    filter_header: &Hash256,
) -> [u8; FILTER_HEADER_RECORD_LEN] {
    let mut out = [0u8; FILTER_HEADER_RECORD_LEN];
    out[..32].copy_from_slice(filter_hash);
    out[32..64].copy_from_slice(filter_header);
    out
}

/// Decodes a 64-byte `Column::BlockFilterHeader` value into `(filter_hash, filter_header)`.
pub fn decode_filter_header_record(bytes: &[u8]) -> Option<(Hash256, Hash256)> {
    if bytes.len() != FILTER_HEADER_RECORD_LEN {
        return None;
    }
    let mut filter_hash = [0u8; 32];
    let mut filter_header = [0u8; 32];
    filter_hash.copy_from_slice(&bytes[..32]);
    filter_header.copy_from_slice(&bytes[32..64]);
    Some((filter_hash, filter_header))
}

/// Returns `true` if any element in `queries` matches the raw encoded BIP 158 basic GCS filter.
pub fn match_any_bytes(
    block_hash: &Hash256,
    filter_bytes: &[u8],
    queries: &[&[u8]],
) -> Result<bool, &'static str> {
    if queries.is_empty() {
        return Ok(false);
    }
    let mut dec = Decoder::new(filter_bytes);
    let n = dec.read_varint().map_err(|_| "invalid GCS varint header")?;
    if n == 0 {
        return Ok(false);
    }
    let (k0, k1) = siphash_keys(block_hash);
    let f = n.saturating_mul(BASIC_FILTER_M);

    let mut query_hashes: Vec<u64> = queries
        .iter()
        .map(|q| hash_to_range(q, k0, k1, f))
        .collect();
    query_hashes.sort_unstable();
    query_hashes.dedup();

    let offset = filter_bytes.len().saturating_sub(dec.remaining());
    let bitstream = &filter_bytes[offset..];
    let mut reader = BitReader::new(bitstream);
    let mut current = 0u64;
    let mut q_idx = 0usize;

    for _ in 0..n {
        let delta = reader
            .read_golomb_rice(BASIC_FILTER_P)
            .ok_or("truncated Golomb-Rice stream")?;
        current = current
            .checked_add(delta)
            .ok_or("Golomb-Rice delta overflow")?;

        while q_idx < query_hashes.len() && query_hashes[q_idx] < current {
            q_idx += 1;
        }
        if q_idx >= query_hashes.len() {
            return Ok(false);
        }
        if query_hashes[q_idx] == current {
            return Ok(true);
        }
    }
    Ok(false)
}

impl BasicBlockFilter {
    /// Builds a BIP 158 basic filter for `block` given the `scriptPubKey`s of spent prevouts.
    pub fn from_block(block_hash: &Hash256, block: &Block, spent_scripts: &[Vec<u8>]) -> Self {
        let slices: Vec<&[u8]> = spent_scripts.iter().map(Vec::as_slice).collect();
        Self::from_block_with_script_slices(block_hash, block, &slices)
    }

    /// Builds a BIP 158 basic filter for `block` given borrowed spent prevout `scriptPubKey` slices.
    pub fn from_block_with_script_slices(
        block_hash: &Hash256,
        block: &Block,
        spent_scripts: &[&[u8]],
    ) -> Self {
        let mut elements: Vec<&[u8]> = Vec::new();
        for tx in &block.transactions {
            for out in &tx.vout {
                if !out.script_pubkey.is_empty() && out.script_pubkey[0] != OP_RETURN {
                    elements.push(out.script_pubkey.as_slice());
                }
            }
        }
        for &script in spent_scripts {
            if !script.is_empty() {
                elements.push(script);
            }
        }
        Self::build(block_hash, &elements)
    }

    /// Builds a BIP 158 basic filter from an arbitrary slice of byte elements.
    pub fn build(block_hash: &Hash256, elements: &[&[u8]]) -> Self {
        let mut unique: Vec<&[u8]> = elements.iter().copied().filter(|e| !e.is_empty()).collect();
        unique.sort_unstable();
        unique.dedup();

        let n = unique.len() as u64;
        let mut enc = Encoder::new();
        enc.write_varint(n);
        let mut content = enc.into_inner();

        if n == 0 {
            return Self {
                content,
                n_elements: 0,
            };
        }

        let (k0, k1) = siphash_keys(block_hash);
        let f = n.saturating_mul(BASIC_FILTER_M);
        let mut hashes: Vec<u64> = unique
            .iter()
            .map(|el| hash_to_range(el, k0, k1, f))
            .collect();
        hashes.sort_unstable();

        let mut writer = BitWriter::new((unique.len() * (usize::from(BASIC_FILTER_P) + 2)) / 8 + 4);
        let mut last = 0u64;
        for h in hashes {
            writer.write_golomb_rice(h - last, BASIC_FILTER_P);
            last = h;
        }
        content.extend_from_slice(&writer.finish());

        Self {
            content,
            n_elements: n,
        }
    }

    /// Returns `sha256d(filter_bytes)` (BIP 157 filter hash).
    pub fn filter_hash(&self) -> Hash256 {
        sha256d(&self.content)
    }

    /// Computes the BIP 157 chained filter header: `sha256d(filter_hash || prev_header)`.
    pub fn filter_header(&self, prev_header: &Hash256) -> Hash256 {
        compute_filter_header(&self.filter_hash(), prev_header)
    }

    /// Returns `true` if any element in `queries` matches the encoded GCS filter.
    pub fn match_any(&self, block_hash: &Hash256, queries: &[&[u8]]) -> Result<bool, &'static str> {
        match_any_bytes(block_hash, &self.content, queries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siphash_2_4_matches_official_reference_vector() {
        // Official SipHash-2-4 test vector: key = 00 01 .. 0f, msg = 00 01 .. 0e (15 bytes)
        let k0 = u64::from_le_bytes([0, 1, 2, 3, 4, 5, 6, 7]);
        let k1 = u64::from_le_bytes([8, 9, 10, 11, 12, 13, 14, 15]);
        let msg: Vec<u8> = (0u8..15).collect();
        assert_eq!(siphash_2_4(k0, k1, &msg), 0xa129_ca61_49be_45e5);
    }

    #[test]
    fn basic_block_filter_roundtrip_match_and_header_chain() {
        let block_hash = [0xab; 32];
        let s1: &[u8] = b"\x76\xa9\x14aaaaaaaaaaaaaaaaaaaa\x88\xac";
        let s2: &[u8] = b"\xa9\x14bbbbbbbbbbbbbbbbbbbb\x87";
        let s3: &[u8] = b"\x76\xa9\x14cccccccccccccccccccc\x88\xac";
        let missing: &[u8] = b"\x76\xa9\x14zzzzzzzzzzzzzzzzzzzz\x88\xac";

        // Duplicate entries must be deduplicated cleanly.
        let filter = BasicBlockFilter::build(&block_hash, &[s1, s2, s1, s3]);
        assert_eq!(filter.n_elements, 3);
        assert!(filter.match_any(&block_hash, &[s1]).expect("match s1"));
        assert!(filter.match_any(&block_hash, &[s2]).expect("match s2"));
        assert!(filter
            .match_any(&block_hash, &[missing, s3])
            .expect("match any"));
        assert!(!filter.match_any(&block_hash, &[missing]).expect("no match"));

        let h0 = [0u8; 32];
        let h1 = filter.filter_header(&h0);
        assert_ne!(h1, h0);
        assert_eq!(h1, filter.filter_header(&h0));
    }

    #[test]
    fn empty_filter_encodes_single_zero_byte_and_matches_nothing() {
        let block_hash = [0x12; 32];
        let filter = BasicBlockFilter::build(&block_hash, &[]);
        assert_eq!(filter.n_elements, 0);
        assert_eq!(filter.content, vec![0x00]);
        assert!(!filter
            .match_any(&block_hash, &[b"anything"])
            .expect("empty match"));
    }

    #[test]
    fn filter_header_record_roundtrip_and_rejects_wrong_len() {
        let fh = [0xaa; 32];
        let hdr = compute_filter_header(&fh, &[0u8; 32]);
        let encoded = encode_filter_header_record(&fh, &hdr);
        assert_eq!(encoded.len(), FILTER_HEADER_RECORD_LEN);
        assert_eq!(decode_filter_header_record(&encoded), Some((fh, hdr)));
        assert_eq!(decode_filter_header_record(&encoded[..63]), None);
        assert_eq!(decode_filter_header_record(&[]), None);
    }
}
