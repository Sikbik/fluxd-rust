//! Transaction types and serialization.

use fluxd_consensus::Hash256;

use crate::encoding::{Decodable, DecodeError, Decoder, Encodable, Encoder};
use crate::hash::sha256d;
use crate::outpoint::OutPoint;

pub const OVERWINTER_VERSION_GROUP_ID: u32 = 0x03C4_8270;
pub const SAPLING_VERSION_GROUP_ID: u32 = 0x892F_2085;

pub const FLUXNODE_TX_VERSION: i32 = 5;
pub const FLUXNODE_TX_UPGRADEABLE_VERSION: i32 = 6;

pub const FLUXNODE_INTERNAL_NORMAL_TX_VERSION: i32 = 1;
pub const FLUXNODE_INTERNAL_P2SH_TX_VERSION: i32 = 2;

pub const FLUXNODE_TX_TYPE_MASK: i32 = 0xFF;
pub const FLUXNODE_TX_TYPE_NORMAL_BIT: i32 = 0x01;
pub const FLUXNODE_TX_TYPE_P2SH_BIT: i32 = 0x02;

pub const FLUXNODE_TX_FEATURE_MASK: i32 = 0xFF00;
pub const FLUXNODE_TX_FEATURE_DELEGATES_BIT: i32 = 0x0100;

pub const FLUXNODE_START_TX_TYPE: u8 = 1 << 1;
pub const FLUXNODE_CONFIRM_TX_TYPE: u8 = 1 << 2;
pub const MAX_CPUBKEY_LEN: usize = 65;

/// Mirrors C++ `CPubKey::GetLen(unsigned char chHeader)` (`src/pubkey.h:58-65`).
#[inline]
pub const fn cpubkey_expected_len(header: u8) -> usize {
    match header {
        2 | 3 => 33,
        4 | 6 | 7 => 65,
        _ => 0,
    }
}

/// Returns `true` iff `bytes` is a canonical C++ `CPubKey` serialization:
/// either empty (`[]`, representing an invalid `CPubKey` where `size() == 0`), or
/// a non-empty key whose byte length matches `cpubkey_expected_len(bytes[0])`
/// (`33` for `0x02`/`0x03`, `65` for `0x04`/`0x06`/`0x07`).
#[inline]
pub fn is_canonical_cpubkey(bytes: &[u8]) -> bool {
    match bytes.first() {
        None => true,
        Some(&header) => {
            let expected = cpubkey_expected_len(header);
            expected != 0 && bytes.len() == expected
        }
    }
}

#[inline]
fn canonical_cpubkey_bytes(bytes: &[u8]) -> &[u8] {
    if is_canonical_cpubkey(bytes) {
        bytes
    } else {
        &[]
    }
}

/// Decodes a C++ `CPubKey` field matching `CPubKey::Unserialize` (`src/pubkey.h:135-147`) and
/// `CheckFluxnodeTx` consensus validation without introducing C++'s uninitialized-memory or
/// silent-truncation hazards:
/// - `len == 0`: empty invalid pubkey (`Vec::new()`).
/// - `len > 65`: skips `len` bytes without heap allocation and normalizes to `Vec::new()`
///   (matching `Invalidate()` -> `size() == 0` in C++ `UpdateHash()`).
/// - `1 <= len <= 65` with header byte outside `{2, 3, 4, 6, 7}`: normalizes to `Vec::new()`
///   (matching `GetLen(vch[0]) == 0` -> `size() == 0` in C++ `UpdateHash()`).
/// - `1 <= len <= 65` with header byte in `{2, 3, 4, 6, 7}` and `len != GetLen(header)`:
///   intentionally rejected with `DecodeError::InvalidData`. In C++, `CPubKey::Unserialize`
///   copies `len` bytes into `vch[65]` and derives `size()` solely from `GetLen(vch[0])`, so
///   `len < GetLen` hashes uninitialized stack/heap bytes in `vch[len..GetLen]` (preventing a
///   deterministic cross-node txid and failing `IsFullyValid()` in `CheckFluxnodeTx`) while
///   `len > GetLen` silently truncates `vch[GetLen..len]` and breaks wire-encoding roundtrip
///   bijection. Rejecting mismatched lengths preserves exact mainnet parity for every valid
///   compressed (`0x02`/`0x03`, 33 bytes), uncompressed/hybrid (`0x04`/`0x06`/`0x07`, 65 bytes),
///   empty, oversized, and unknown-header pubkey while failing closed on malformed inputs.
fn decode_cpubkey(decoder: &mut Decoder) -> Result<Vec<u8>, DecodeError> {
    let len = decoder.read_varint()?;
    let len = usize::try_from(len).map_err(|_| DecodeError::SizeTooLarge)?;
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > MAX_CPUBKEY_LEN {
        if decoder.remaining() < len {
            return Err(DecodeError::UnexpectedEof);
        }
        let mut remaining = len;
        while remaining >= 64 {
            let _ = decoder.read_fixed::<64>()?;
            remaining -= 64;
        }
        for _ in 0..remaining {
            let _ = decoder.read_u8()?;
        }
        return Ok(Vec::new());
    }
    let raw = decoder.read_bytes(len)?;
    let expected = cpubkey_expected_len(raw[0]);
    if expected == 0 {
        return Ok(Vec::new());
    }
    if raw.len() != expected {
        return Err(DecodeError::InvalidData(
            "pubkey length does not match header byte",
        ));
    }
    Ok(raw)
}

fn decode_confirm_ip(decoder: &mut Decoder) -> Result<(String, Option<Vec<u8>>), DecodeError> {
    let raw = decoder.read_var_bytes()?;
    match String::from_utf8(raw) {
        Ok(ip) => Ok((ip, None)),
        Err(err) => {
            let raw = err.into_bytes();
            let ip = String::from_utf8_lossy(&raw).into_owned();
            Ok((ip, Some(raw)))
        }
    }
}

pub const ZC_NUM_JS_INPUTS: usize = 2;
pub const ZC_NUM_JS_OUTPUTS: usize = 2;
pub const ZC_NOTE_CIPHERTEXT_SIZE: usize = 601;
pub const SAPLING_ENC_CIPHERTEXT_SIZE: usize = 580;
pub const SAPLING_OUT_CIPHERTEXT_SIZE: usize = 80;
pub const GROTH_PROOF_SIZE: usize = 192;
pub const PHGR_PROOF_SIZE: usize = 296;

pub fn has_conflicting_bits(version: i32) -> bool {
    (version & FLUXNODE_TX_TYPE_NORMAL_BIT) != 0 && (version & FLUXNODE_TX_TYPE_P2SH_BIT) != 0
}

pub fn is_flux_tx_normal_type(version: i32, include_bit_check: bool) -> bool {
    if include_bit_check {
        if has_conflicting_bits(version) {
            return false;
        }
        return (version & FLUXNODE_TX_TYPE_NORMAL_BIT) != 0
            || version == FLUXNODE_INTERNAL_NORMAL_TX_VERSION;
    }
    version == FLUXNODE_INTERNAL_NORMAL_TX_VERSION
}

pub fn is_flux_tx_p2sh_type(version: i32, include_bit_check: bool) -> bool {
    if include_bit_check {
        if has_conflicting_bits(version) {
            return false;
        }
        return (version & FLUXNODE_TX_TYPE_P2SH_BIT) != 0
            || version == FLUXNODE_INTERNAL_P2SH_TX_VERSION;
    }
    version == FLUXNODE_INTERNAL_P2SH_TX_VERSION
}

pub fn has_flux_tx_delegates_feature(version: i32) -> bool {
    (version & FLUXNODE_TX_FEATURE_DELEGATES_BIT) != 0
}

#[derive(Clone, Debug, PartialEq)]
pub struct TxIn {
    pub prevout: OutPoint,
    pub script_sig: Vec<u8>,
    pub sequence: u32,
}

impl Encodable for TxIn {
    fn consensus_encode(&self, encoder: &mut Encoder) {
        self.prevout.consensus_encode(encoder);
        encoder.write_var_bytes(&self.script_sig);
        encoder.write_u32_le(self.sequence);
    }
}

impl Decodable for TxIn {
    fn consensus_decode(decoder: &mut Decoder) -> Result<Self, DecodeError> {
        let prevout = OutPoint::consensus_decode(decoder)?;
        let script_sig = decoder.read_var_bytes()?;
        let sequence = decoder.read_u32_le()?;
        Ok(Self {
            prevout,
            script_sig,
            sequence,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TxOut {
    pub value: i64,
    pub script_pubkey: Vec<u8>,
}

impl Encodable for TxOut {
    fn consensus_encode(&self, encoder: &mut Encoder) {
        encoder.write_i64_le(self.value);
        encoder.write_var_bytes(&self.script_pubkey);
    }
}

impl Decodable for TxOut {
    fn consensus_decode(decoder: &mut Decoder) -> Result<Self, DecodeError> {
        let value = decoder.read_i64_le()?;
        let script_pubkey = decoder.read_var_bytes()?;
        Ok(Self {
            value,
            script_pubkey,
        })
    }
}

pub type GrothProof = [u8; GROTH_PROOF_SIZE];
pub type PhgrProof = [u8; PHGR_PROOF_SIZE];
pub type JoinSplitCiphertext = [u8; ZC_NOTE_CIPHERTEXT_SIZE];
pub type SaplingEncCiphertext = [u8; SAPLING_ENC_CIPHERTEXT_SIZE];
pub type SaplingOutCiphertext = [u8; SAPLING_OUT_CIPHERTEXT_SIZE];

#[derive(Clone, Debug, PartialEq)]
pub enum SproutProof {
    Groth(GrothProof),
    Phgr(PhgrProof),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpendDescription {
    pub cv: Hash256,
    pub anchor: Hash256,
    pub nullifier: Hash256,
    pub rk: Hash256,
    pub zkproof: GrothProof,
    pub spend_auth_sig: [u8; 64],
}

impl Encodable for SpendDescription {
    fn consensus_encode(&self, encoder: &mut Encoder) {
        encoder.write_hash_le(&self.cv);
        encoder.write_hash_le(&self.anchor);
        encoder.write_hash_le(&self.nullifier);
        encoder.write_hash_le(&self.rk);
        encoder.write_bytes(&self.zkproof);
        encoder.write_bytes(&self.spend_auth_sig);
    }
}

impl Decodable for SpendDescription {
    fn consensus_decode(decoder: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            cv: decoder.read_hash_le()?,
            anchor: decoder.read_hash_le()?,
            nullifier: decoder.read_hash_le()?,
            rk: decoder.read_hash_le()?,
            zkproof: decoder.read_fixed::<GROTH_PROOF_SIZE>()?,
            spend_auth_sig: decoder.read_fixed::<64>()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutputDescription {
    pub cv: Hash256,
    pub cm: Hash256,
    pub ephemeral_key: Hash256,
    pub enc_ciphertext: SaplingEncCiphertext,
    pub out_ciphertext: SaplingOutCiphertext,
    pub zkproof: GrothProof,
}

impl Encodable for OutputDescription {
    fn consensus_encode(&self, encoder: &mut Encoder) {
        encoder.write_hash_le(&self.cv);
        encoder.write_hash_le(&self.cm);
        encoder.write_hash_le(&self.ephemeral_key);
        encoder.write_bytes(&self.enc_ciphertext);
        encoder.write_bytes(&self.out_ciphertext);
        encoder.write_bytes(&self.zkproof);
    }
}

impl Decodable for OutputDescription {
    fn consensus_decode(decoder: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self {
            cv: decoder.read_hash_le()?,
            cm: decoder.read_hash_le()?,
            ephemeral_key: decoder.read_hash_le()?,
            enc_ciphertext: decoder.read_fixed::<SAPLING_ENC_CIPHERTEXT_SIZE>()?,
            out_ciphertext: decoder.read_fixed::<SAPLING_OUT_CIPHERTEXT_SIZE>()?,
            zkproof: decoder.read_fixed::<GROTH_PROOF_SIZE>()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct JoinSplit {
    pub vpub_old: i64,
    pub vpub_new: i64,
    pub anchor: Hash256,
    pub nullifiers: [Hash256; ZC_NUM_JS_INPUTS],
    pub commitments: [Hash256; ZC_NUM_JS_OUTPUTS],
    pub ephemeral_key: Hash256,
    pub random_seed: Hash256,
    pub macs: [Hash256; ZC_NUM_JS_INPUTS],
    pub proof: SproutProof,
    pub ciphertexts: [JoinSplitCiphertext; ZC_NUM_JS_OUTPUTS],
}

impl JoinSplit {
    pub fn consensus_encode_with(
        &self,
        encoder: &mut Encoder,
        use_groth: bool,
    ) -> Result<(), TransactionEncodeError> {
        encoder.write_i64_le(self.vpub_old);
        encoder.write_i64_le(self.vpub_new);
        encoder.write_hash_le(&self.anchor);
        for nullifier in &self.nullifiers {
            encoder.write_hash_le(nullifier);
        }
        for commitment in &self.commitments {
            encoder.write_hash_le(commitment);
        }
        encoder.write_hash_le(&self.ephemeral_key);
        encoder.write_hash_le(&self.random_seed);
        for mac in &self.macs {
            encoder.write_hash_le(mac);
        }
        match (&self.proof, use_groth) {
            (SproutProof::Groth(proof), true) => encoder.write_bytes(proof),
            (SproutProof::Phgr(proof), false) => encoder.write_bytes(proof),
            _ => {
                return Err(TransactionEncodeError::InvalidTransactionFormat(
                    "joinsplit proof does not match transaction format",
                ))
            }
        }
        for ciphertext in &self.ciphertexts {
            encoder.write_bytes(ciphertext);
        }
        Ok(())
    }

    fn consensus_decode_with(decoder: &mut Decoder, use_groth: bool) -> Result<Self, DecodeError> {
        let vpub_old = decoder.read_i64_le()?;
        let vpub_new = decoder.read_i64_le()?;
        let anchor = decoder.read_hash_le()?;
        let mut nullifiers: [Hash256; ZC_NUM_JS_INPUTS] = [[0u8; 32]; ZC_NUM_JS_INPUTS];
        for slot in &mut nullifiers {
            *slot = decoder.read_hash_le()?;
        }
        let mut commitments: [Hash256; ZC_NUM_JS_OUTPUTS] = [[0u8; 32]; ZC_NUM_JS_OUTPUTS];
        for slot in &mut commitments {
            *slot = decoder.read_hash_le()?;
        }
        let ephemeral_key = decoder.read_hash_le()?;
        let random_seed = decoder.read_hash_le()?;
        let mut macs: [Hash256; ZC_NUM_JS_INPUTS] = [[0u8; 32]; ZC_NUM_JS_INPUTS];
        for slot in &mut macs {
            *slot = decoder.read_hash_le()?;
        }
        let proof = if use_groth {
            SproutProof::Groth(decoder.read_fixed::<GROTH_PROOF_SIZE>()?)
        } else {
            let proof = decoder.read_fixed::<PHGR_PROOF_SIZE>()?;
            validate_phgr_proof_prefixes(&proof)?;
            SproutProof::Phgr(proof)
        };
        let mut ciphertexts: [JoinSplitCiphertext; ZC_NUM_JS_OUTPUTS] =
            [[0u8; ZC_NOTE_CIPHERTEXT_SIZE]; ZC_NUM_JS_OUTPUTS];
        for slot in &mut ciphertexts {
            *slot = decoder.read_fixed::<ZC_NOTE_CIPHERTEXT_SIZE>()?;
        }
        Ok(Self {
            vpub_old,
            vpub_new,
            anchor,
            nullifiers,
            commitments,
            ephemeral_key,
            random_seed,
            macs,
            proof,
            ciphertexts,
        })
    }
}

/// Validates the 8 compressed G1/G2 leading prefix bytes of a 296-byte PHGR proof,
/// matching C++ `libflux::PHGRProof` (`flux/Proof.hpp:70-185`):
/// `g_A, g_A_prime` (G1, 33B each), `g_B` (G2, 65B), `g_B_prime, g_C, g_C_prime, g_K, g_H` (G1, 33B each).
pub fn validate_phgr_proof_prefixes(proof: &PhgrProof) -> Result<(), DecodeError> {
    const G1_PREFIX_MASK: u8 = 0x02;
    const G2_PREFIX_MASK: u8 = 0x0a;
    const G1_OFFSETS: [usize; 7] = [0, 33, 131, 164, 197, 230, 263];
    const G2_OFFSET: usize = 66;

    for offset in G1_OFFSETS {
        if (proof[offset] & !1) != G1_PREFIX_MASK {
            return Err(DecodeError::InvalidData(
                "lead byte of PHGR G1 point not recognized",
            ));
        }
    }
    if (proof[G2_OFFSET] & !1) != G2_PREFIX_MASK {
        return Err(DecodeError::InvalidData(
            "lead byte of PHGR G2 point not recognized",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq)]
pub struct FluxnodeDelegates {
    pub version: u8,
    pub kind: u8,
    pub delegate_starting_keys: Vec<Vec<u8>>,
}

impl FluxnodeDelegates {
    pub const MAX_PUBKEYS_LENGTH: usize = 4;
    pub const INITIAL_VERSION: u8 = 1;
    pub const NONE: u8 = 0;
    pub const UPDATE: u8 = 1;
    pub const SIGNING: u8 = 2;
}

impl Encodable for FluxnodeDelegates {
    fn consensus_encode(&self, encoder: &mut Encoder) {
        encoder.write_u8(self.version);
        encoder.write_u8(self.kind);
        if self.version == Self::INITIAL_VERSION && self.kind == Self::UPDATE {
            encoder.write_varint(self.delegate_starting_keys.len() as u64);
            for key in &self.delegate_starting_keys {
                encoder.write_var_bytes(canonical_cpubkey_bytes(key));
            }
        }
    }
}

impl Decodable for FluxnodeDelegates {
    fn consensus_decode(decoder: &mut Decoder) -> Result<Self, DecodeError> {
        let version = decoder.read_u8()?;
        let kind = decoder.read_u8()?;
        let mut delegate_starting_keys = Vec::new();
        if version == Self::INITIAL_VERSION && kind == Self::UPDATE {
            let count = decoder.read_varint()?;
            let count = usize::try_from(count).map_err(|_| DecodeError::SizeTooLarge)?;
            delegate_starting_keys.reserve(decoder.bounded_capacity(count, 1));
            for _ in 0..count {
                delegate_starting_keys.push(decode_cpubkey(decoder)?);
            }
        }
        Ok(Self {
            version,
            kind,
            delegate_starting_keys,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FluxnodeConfirmTx {
    pub collateral: OutPoint,
    pub sig_time: u32,
    pub benchmark_tier: u8,
    pub benchmark_sig_time: u32,
    pub update_type: u8,
    pub ip: String,
    /// Raw wire bytes for `ip` when the serialized `std::string` was not valid UTF-8.
    /// `None` when `ip` is lossless UTF-8.
    pub ip_raw: Option<Vec<u8>>,
    pub sig: Vec<u8>,
    pub benchmark_sig: Vec<u8>,
}

impl FluxnodeConfirmTx {
    /// Returns the exact consensus wire bytes of `ip`, preserving non-UTF-8 payloads
    /// identically to C++ `std::string` (`src/primitives/transaction.h:766,816`).
    pub fn ip_bytes(&self) -> &[u8] {
        self.ip_raw.as_deref().unwrap_or(self.ip.as_bytes())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FluxnodeStartV5 {
    pub collateral: OutPoint,
    pub collateral_pubkey: Vec<u8>,
    pub pubkey: Vec<u8>,
    pub sig_time: u32,
    pub sig: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FluxnodeStartVariantV6 {
    Normal {
        collateral: OutPoint,
        collateral_pubkey: Vec<u8>,
        pubkey: Vec<u8>,
        sig_time: u32,
        sig: Vec<u8>,
    },
    P2sh {
        collateral: OutPoint,
        pubkey: Vec<u8>,
        redeem_script: Vec<u8>,
        sig_time: u32,
        sig: Vec<u8>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct FluxnodeStartV6 {
    pub flux_tx_version: i32,
    pub variant: FluxnodeStartVariantV6,
    pub using_delegates: bool,
    pub delegates: Option<FluxnodeDelegates>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FluxnodeTxV5 {
    Start(FluxnodeStartV5),
    Confirm(FluxnodeConfirmTx),
}

#[derive(Clone, Debug, PartialEq)]
pub enum FluxnodeTxV6 {
    Start(FluxnodeStartV6),
    Confirm(FluxnodeConfirmTx),
}

#[derive(Clone, Debug, PartialEq)]
pub enum FluxnodeTx {
    V5(FluxnodeTxV5),
    V6(FluxnodeTxV6),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Transaction {
    pub f_overwintered: bool,
    pub version: i32,
    pub version_group_id: u32,
    pub vin: Vec<TxIn>,
    pub vout: Vec<TxOut>,
    pub lock_time: u32,
    pub expiry_height: u32,
    pub value_balance: i64,
    pub shielded_spends: Vec<SpendDescription>,
    pub shielded_outputs: Vec<OutputDescription>,
    pub join_splits: Vec<JoinSplit>,
    pub join_split_pub_key: [u8; 32],
    pub join_split_sig: [u8; 64],
    pub binding_sig: [u8; 64],
    pub fluxnode: Option<FluxnodeTx>,
}

impl Transaction {
    pub fn header(&self) -> u32 {
        let mut header = self.version as u32;
        if self.f_overwintered {
            header |= 1 << 31;
        }
        header
    }

    pub fn consensus_encode(&self) -> Result<Vec<u8>, TransactionEncodeError> {
        self.encode_with_mode(true)
    }

    pub fn consensus_encode_for_hash(&self) -> Result<Vec<u8>, TransactionEncodeError> {
        self.encode_with_mode(false)
    }

    pub fn txid(&self) -> Result<Hash256, TransactionEncodeError> {
        Ok(sha256d(&self.consensus_encode_for_hash()?))
    }

    fn encode_with_mode(
        &self,
        include_signatures: bool,
    ) -> Result<Vec<u8>, TransactionEncodeError> {
        let estimated_cap = 32usize
            .saturating_add(self.vin.len().saturating_mul(150))
            .saturating_add(self.vout.len().saturating_mul(36))
            .saturating_add(self.shielded_spends.len().saturating_mul(384))
            .saturating_add(self.shielded_outputs.len().saturating_mul(948))
            .saturating_add(self.join_splits.len().saturating_mul(1_802));
        let mut encoder = Encoder::with_capacity(estimated_cap.min(64 * 1024));
        let mut header = self.version as u32;
        if self.f_overwintered {
            header |= 1 << 31;
        }
        encoder.write_u32_le(header);

        if self.f_overwintered {
            encoder.write_u32_le(self.version_group_id);
        }

        if self.version == FLUXNODE_TX_VERSION {
            if self.f_overwintered {
                return Err(TransactionEncodeError::InvalidTransactionFormat(
                    "fluxnode tx must not be overwintered",
                ));
            }
            let fluxnode =
                self.fluxnode
                    .as_ref()
                    .ok_or(TransactionEncodeError::InvalidTransactionFormat(
                        "missing fluxnode payload for v5",
                    ))?;
            encode_fluxnode_v5(fluxnode, &mut encoder, include_signatures)?;
            return Ok(encoder.into_inner());
        }

        if self.version == FLUXNODE_TX_UPGRADEABLE_VERSION {
            if self.f_overwintered {
                return Err(TransactionEncodeError::InvalidTransactionFormat(
                    "fluxnode tx must not be overwintered",
                ));
            }
            let fluxnode =
                self.fluxnode
                    .as_ref()
                    .ok_or(TransactionEncodeError::InvalidTransactionFormat(
                        "missing fluxnode payload for v6",
                    ))?;
            encode_fluxnode_v6(fluxnode, &mut encoder, include_signatures)?;
            return Ok(encoder.into_inner());
        }

        let is_overwinter_v3 = self.f_overwintered
            && self.version_group_id == OVERWINTER_VERSION_GROUP_ID
            && self.version == 3;
        let is_sapling_v4 = self.f_overwintered
            && self.version_group_id == SAPLING_VERSION_GROUP_ID
            && self.version == 4;

        if self.f_overwintered && !(is_overwinter_v3 || is_sapling_v4) {
            return Err(TransactionEncodeError::InvalidTransactionFormat(
                "unknown overwinter transaction format",
            ));
        }

        encoder.write_varint(self.vin.len() as u64);
        for input in &self.vin {
            input.consensus_encode(&mut encoder);
        }
        encoder.write_varint(self.vout.len() as u64);
        for output in &self.vout {
            output.consensus_encode(&mut encoder);
        }
        encoder.write_u32_le(self.lock_time);

        if is_overwinter_v3 || is_sapling_v4 {
            encoder.write_u32_le(self.expiry_height);
        }
        if is_sapling_v4 {
            encoder.write_i64_le(self.value_balance);
            write_vec(&mut encoder, &self.shielded_spends);
            write_vec(&mut encoder, &self.shielded_outputs);
        }

        if self.version >= 2 {
            encoder.write_varint(self.join_splits.len() as u64);
            let use_groth = self.f_overwintered && self.version >= 4;
            for join_split in &self.join_splits {
                join_split.consensus_encode_with(&mut encoder, use_groth)?;
            }
            if !self.join_splits.is_empty() {
                encoder.write_bytes(&self.join_split_pub_key);
                encoder.write_bytes(&self.join_split_sig);
            }
        }

        if is_sapling_v4 && !(self.shielded_spends.is_empty() && self.shielded_outputs.is_empty()) {
            encoder.write_bytes(&self.binding_sig);
        }

        Ok(encoder.into_inner())
    }

    pub fn consensus_decode(bytes: &[u8]) -> Result<Self, TransactionDecodeError> {
        Self::decode_with_mode(bytes, true)
    }

    pub fn consensus_decode_for_hash(bytes: &[u8]) -> Result<Self, TransactionDecodeError> {
        Self::decode_with_mode(bytes, false)
    }

    fn decode_with_mode(
        bytes: &[u8],
        include_signatures: bool,
    ) -> Result<Self, TransactionDecodeError> {
        let mut decoder = Decoder::new(bytes);
        let tx = Self::decode_from(&mut decoder, include_signatures)?;
        if !decoder.is_empty() {
            return Err(TransactionDecodeError::Decode(DecodeError::TrailingBytes));
        }
        Ok(tx)
    }

    pub(crate) fn decode_from(
        decoder: &mut Decoder,
        include_signatures: bool,
    ) -> Result<Self, TransactionDecodeError> {
        let header = decoder.read_u32_le()?;
        let f_overwintered = (header >> 31) != 0;
        let version = (header & 0x7fff_ffff) as i32;
        let version_group_id = if f_overwintered {
            decoder.read_u32_le()?
        } else {
            0
        };

        let is_overwinter_v3 =
            f_overwintered && version_group_id == OVERWINTER_VERSION_GROUP_ID && version == 3;
        let is_sapling_v4 =
            f_overwintered && version_group_id == SAPLING_VERSION_GROUP_ID && version == 4;

        if f_overwintered && !(is_overwinter_v3 || is_sapling_v4) {
            return Err(TransactionDecodeError::InvalidTransactionFormat(
                "unknown overwinter transaction format",
            ));
        }

        if version == FLUXNODE_TX_VERSION {
            if f_overwintered {
                return Err(TransactionDecodeError::InvalidTransactionFormat(
                    "fluxnode tx must not be overwintered",
                ));
            }
            let fluxnode = decode_fluxnode_v5(decoder, include_signatures)?;
            return Ok(Transaction {
                f_overwintered,
                version,
                version_group_id,
                vin: Vec::new(),
                vout: Vec::new(),
                lock_time: 0,
                expiry_height: 0,
                value_balance: 0,
                shielded_spends: Vec::new(),
                shielded_outputs: Vec::new(),
                join_splits: Vec::new(),
                join_split_pub_key: [0u8; 32],
                join_split_sig: [0u8; 64],
                binding_sig: [0u8; 64],
                fluxnode: Some(FluxnodeTx::V5(fluxnode)),
            });
        }

        if version == FLUXNODE_TX_UPGRADEABLE_VERSION {
            if f_overwintered {
                return Err(TransactionDecodeError::InvalidTransactionFormat(
                    "fluxnode tx must not be overwintered",
                ));
            }
            let fluxnode = decode_fluxnode_v6(decoder, include_signatures)?;
            return Ok(Transaction {
                f_overwintered,
                version,
                version_group_id,
                vin: Vec::new(),
                vout: Vec::new(),
                lock_time: 0,
                expiry_height: 0,
                value_balance: 0,
                shielded_spends: Vec::new(),
                shielded_outputs: Vec::new(),
                join_splits: Vec::new(),
                join_split_pub_key: [0u8; 32],
                join_split_sig: [0u8; 64],
                binding_sig: [0u8; 64],
                fluxnode: Some(FluxnodeTx::V6(fluxnode)),
            });
        }

        let vin = read_vec_bounded(decoder, 41)?;
        let vout = read_vec_bounded(decoder, 9)?;
        let lock_time = decoder.read_u32_le()?;
        let expiry_height = if is_overwinter_v3 || is_sapling_v4 {
            decoder.read_u32_le()?
        } else {
            0
        };

        let (value_balance, shielded_spends, shielded_outputs) = if is_sapling_v4 {
            let value_balance = decoder.read_i64_le()?;
            let shielded_spends = read_vec_bounded(decoder, 384)?;
            let shielded_outputs = read_vec_bounded(decoder, 948)?;
            (value_balance, shielded_spends, shielded_outputs)
        } else {
            (0, Vec::new(), Vec::new())
        };

        let (join_splits, join_split_pub_key, join_split_sig) = if version >= 2 {
            let count = decoder.read_varint()?;
            let count = usize::try_from(count).map_err(|_| DecodeError::SizeTooLarge)?;
            let use_groth = f_overwintered && version >= 4;
            let min_js_bytes = if use_groth { 1698 } else { 1802 };
            let mut join_splits = Vec::with_capacity(decoder.bounded_capacity(count, min_js_bytes));
            for _ in 0..count {
                join_splits.push(JoinSplit::consensus_decode_with(decoder, use_groth)?);
            }
            let mut join_split_pub_key = [0u8; 32];
            let mut join_split_sig = [0u8; 64];
            if !join_splits.is_empty() {
                join_split_pub_key = decoder.read_fixed::<32>()?;
                join_split_sig = decoder.read_fixed::<64>()?;
            }
            (join_splits, join_split_pub_key, join_split_sig)
        } else {
            (Vec::new(), [0u8; 32], [0u8; 64])
        };

        let binding_sig =
            if is_sapling_v4 && !(shielded_spends.is_empty() && shielded_outputs.is_empty()) {
                decoder.read_fixed::<64>()?
            } else {
                [0u8; 64]
            };

        Ok(Transaction {
            f_overwintered,
            version,
            version_group_id,
            vin,
            vout,
            lock_time,
            expiry_height,
            value_balance,
            shielded_spends,
            shielded_outputs,
            join_splits,
            join_split_pub_key,
            join_split_sig,
            binding_sig,
            fluxnode: None,
        })
    }
}

fn write_vec<T: Encodable>(encoder: &mut Encoder, values: &[T]) {
    encoder.write_varint(values.len() as u64);
    for value in values {
        value.consensus_encode(encoder);
    }
}

fn read_vec_bounded<T: Decodable>(
    decoder: &mut Decoder,
    min_item_bytes: usize,
) -> Result<Vec<T>, DecodeError> {
    let count = decoder.read_varint()?;
    let count = usize::try_from(count).map_err(|_| DecodeError::SizeTooLarge)?;
    let mut values = Vec::with_capacity(decoder.bounded_capacity(count, min_item_bytes));
    for _ in 0..count {
        values.push(T::consensus_decode(decoder)?);
    }
    Ok(values)
}

fn encode_fluxnode_v5(
    fluxnode: &FluxnodeTx,
    encoder: &mut Encoder,
    include_signatures: bool,
) -> Result<(), TransactionEncodeError> {
    let body = match fluxnode {
        FluxnodeTx::V5(body) => body,
        _ => {
            return Err(TransactionEncodeError::InvalidTransactionFormat(
                "expected v5 fluxnode payload",
            ))
        }
    };

    match body {
        FluxnodeTxV5::Start(start) => {
            encoder.write_u8(FLUXNODE_START_TX_TYPE);
            start.collateral.consensus_encode(encoder);
            encoder.write_var_bytes(canonical_cpubkey_bytes(&start.collateral_pubkey));
            encoder.write_var_bytes(canonical_cpubkey_bytes(&start.pubkey));
            encoder.write_u32_le(start.sig_time);
            if include_signatures {
                encoder.write_var_bytes(&start.sig);
            }
        }
        FluxnodeTxV5::Confirm(confirm) => {
            encoder.write_u8(FLUXNODE_CONFIRM_TX_TYPE);
            confirm.collateral.consensus_encode(encoder);
            encoder.write_u32_le(confirm.sig_time);
            encoder.write_u8(confirm.benchmark_tier);
            encoder.write_u32_le(confirm.benchmark_sig_time);
            encoder.write_u8(confirm.update_type);
            encoder.write_var_bytes(confirm.ip_bytes());
            if include_signatures {
                encoder.write_var_bytes(&confirm.sig);
                encoder.write_var_bytes(&confirm.benchmark_sig);
            }
        }
    }

    Ok(())
}

fn encode_fluxnode_v6(
    fluxnode: &FluxnodeTx,
    encoder: &mut Encoder,
    include_signatures: bool,
) -> Result<(), TransactionEncodeError> {
    let body = match fluxnode {
        FluxnodeTx::V6(body) => body,
        _ => {
            return Err(TransactionEncodeError::InvalidTransactionFormat(
                "expected v6 fluxnode payload",
            ))
        }
    };

    match body {
        FluxnodeTxV6::Start(start) => {
            encoder.write_u8(FLUXNODE_START_TX_TYPE);
            encoder.write_i32_le(start.flux_tx_version);

            let is_normal = is_flux_tx_normal_type(start.flux_tx_version, true)
                && (start.flux_tx_version & FLUXNODE_TX_TYPE_P2SH_BIT) == 0;
            let is_p2sh = is_flux_tx_p2sh_type(start.flux_tx_version, true);

            if is_normal {
                if let FluxnodeStartVariantV6::Normal {
                    collateral,
                    collateral_pubkey,
                    pubkey,
                    sig_time,
                    sig,
                } = &start.variant
                {
                    collateral.consensus_encode(encoder);
                    encoder.write_var_bytes(canonical_cpubkey_bytes(collateral_pubkey));
                    encoder.write_var_bytes(canonical_cpubkey_bytes(pubkey));
                    encoder.write_u32_le(*sig_time);
                    if include_signatures {
                        encoder.write_var_bytes(sig);
                    }
                } else {
                    return Err(TransactionEncodeError::InvalidTransactionFormat(
                        "fluxnode v6 normal start missing fields",
                    ));
                }
            } else if is_p2sh {
                if let FluxnodeStartVariantV6::P2sh {
                    collateral,
                    pubkey,
                    redeem_script,
                    sig_time,
                    sig,
                } = &start.variant
                {
                    collateral.consensus_encode(encoder);
                    encoder.write_var_bytes(canonical_cpubkey_bytes(pubkey));
                    encoder.write_var_bytes(redeem_script);
                    encoder.write_u32_le(*sig_time);
                    if include_signatures {
                        encoder.write_var_bytes(sig);
                    }
                } else {
                    return Err(TransactionEncodeError::InvalidTransactionFormat(
                        "fluxnode v6 p2sh start missing fields",
                    ));
                }
            } else {
                return Err(TransactionEncodeError::InvalidTransactionFormat(
                    "fluxnode v6 start has invalid version bits",
                ));
            }

            if has_flux_tx_delegates_feature(start.flux_tx_version) {
                encoder.write_u8(if start.using_delegates { 1 } else { 0 });
                if start.using_delegates {
                    let delegates = start.delegates.as_ref().ok_or(
                        TransactionEncodeError::InvalidTransactionFormat(
                            "missing delegates data for fluxnode v6 start",
                        ),
                    )?;
                    delegates.consensus_encode(encoder);
                }
            }
        }
        FluxnodeTxV6::Confirm(confirm) => {
            encoder.write_u8(FLUXNODE_CONFIRM_TX_TYPE);
            confirm.collateral.consensus_encode(encoder);
            encoder.write_u32_le(confirm.sig_time);
            encoder.write_u8(confirm.benchmark_tier);
            encoder.write_u32_le(confirm.benchmark_sig_time);
            encoder.write_u8(confirm.update_type);
            encoder.write_var_bytes(confirm.ip_bytes());
            if include_signatures {
                encoder.write_var_bytes(&confirm.sig);
                encoder.write_var_bytes(&confirm.benchmark_sig);
            }
        }
    }

    Ok(())
}

fn decode_fluxnode_v5(
    decoder: &mut Decoder,
    include_signatures: bool,
) -> Result<FluxnodeTxV5, TransactionDecodeError> {
    let tx_type = decoder.read_u8()?;
    match tx_type {
        FLUXNODE_START_TX_TYPE => {
            let collateral = OutPoint::consensus_decode(decoder)?;
            let collateral_pubkey = decode_cpubkey(decoder)?;
            let pubkey = decode_cpubkey(decoder)?;
            let sig_time = decoder.read_u32_le()?;
            let sig = if include_signatures {
                decoder.read_var_bytes()?
            } else {
                Vec::new()
            };
            Ok(FluxnodeTxV5::Start(FluxnodeStartV5 {
                collateral,
                collateral_pubkey,
                pubkey,
                sig_time,
                sig,
            }))
        }
        FLUXNODE_CONFIRM_TX_TYPE => {
            let collateral = OutPoint::consensus_decode(decoder)?;
            let sig_time = decoder.read_u32_le()?;
            let benchmark_tier = decoder.read_u8()?;
            let benchmark_sig_time = decoder.read_u32_le()?;
            let update_type = decoder.read_u8()?;
            let (ip, ip_raw) = decode_confirm_ip(decoder)?;
            let (sig, benchmark_sig) = if include_signatures {
                (decoder.read_var_bytes()?, decoder.read_var_bytes()?)
            } else {
                (Vec::new(), Vec::new())
            };
            Ok(FluxnodeTxV5::Confirm(FluxnodeConfirmTx {
                collateral,
                sig_time,
                benchmark_tier,
                benchmark_sig_time,
                update_type,
                ip,
                ip_raw,
                sig,
                benchmark_sig,
            }))
        }
        _ => Err(TransactionDecodeError::InvalidTransactionFormat(
            "unknown fluxnode v5 transaction type",
        )),
    }
}

fn decode_fluxnode_v6(
    decoder: &mut Decoder,
    include_signatures: bool,
) -> Result<FluxnodeTxV6, TransactionDecodeError> {
    let tx_type = decoder.read_u8()?;
    match tx_type {
        FLUXNODE_START_TX_TYPE => {
            let flux_tx_version = decoder.read_i32_le()?;
            let is_normal = is_flux_tx_normal_type(flux_tx_version, true)
                && (flux_tx_version & FLUXNODE_TX_TYPE_P2SH_BIT) == 0;
            let is_p2sh = is_flux_tx_p2sh_type(flux_tx_version, true);

            let variant = if is_normal {
                let collateral = OutPoint::consensus_decode(decoder)?;
                let collateral_pubkey = decode_cpubkey(decoder)?;
                let pubkey = decode_cpubkey(decoder)?;
                let sig_time = decoder.read_u32_le()?;
                let sig = if include_signatures {
                    decoder.read_var_bytes()?
                } else {
                    Vec::new()
                };
                FluxnodeStartVariantV6::Normal {
                    collateral,
                    collateral_pubkey,
                    pubkey,
                    sig_time,
                    sig,
                }
            } else if is_p2sh {
                let collateral = OutPoint::consensus_decode(decoder)?;
                let pubkey = decode_cpubkey(decoder)?;
                let redeem_script = decoder.read_var_bytes()?;
                let sig_time = decoder.read_u32_le()?;
                let sig = if include_signatures {
                    decoder.read_var_bytes()?
                } else {
                    Vec::new()
                };
                FluxnodeStartVariantV6::P2sh {
                    collateral,
                    pubkey,
                    redeem_script,
                    sig_time,
                    sig,
                }
            } else {
                return Err(TransactionDecodeError::InvalidTransactionFormat(
                    "fluxnode v6 start has invalid version bits",
                ));
            };

            let (using_delegates, delegates) = if has_flux_tx_delegates_feature(flux_tx_version) {
                let using_delegates = decoder.read_bool()?;
                let delegates = if using_delegates {
                    Some(FluxnodeDelegates::consensus_decode(decoder)?)
                } else {
                    None
                };
                (using_delegates, delegates)
            } else {
                (false, None)
            };

            Ok(FluxnodeTxV6::Start(FluxnodeStartV6 {
                flux_tx_version,
                variant,
                using_delegates,
                delegates,
            }))
        }
        FLUXNODE_CONFIRM_TX_TYPE => {
            let collateral = OutPoint::consensus_decode(decoder)?;
            let sig_time = decoder.read_u32_le()?;
            let benchmark_tier = decoder.read_u8()?;
            let benchmark_sig_time = decoder.read_u32_le()?;
            let update_type = decoder.read_u8()?;
            let (ip, ip_raw) = decode_confirm_ip(decoder)?;
            let (sig, benchmark_sig) = if include_signatures {
                (decoder.read_var_bytes()?, decoder.read_var_bytes()?)
            } else {
                (Vec::new(), Vec::new())
            };
            Ok(FluxnodeTxV6::Confirm(FluxnodeConfirmTx {
                collateral,
                sig_time,
                benchmark_tier,
                benchmark_sig_time,
                update_type,
                ip,
                ip_raw,
                sig,
                benchmark_sig,
            }))
        }
        _ => Err(TransactionDecodeError::InvalidTransactionFormat(
            "unknown fluxnode v6 transaction type",
        )),
    }
}

#[derive(Debug)]
pub enum TransactionDecodeError {
    Decode(DecodeError),
    InvalidTransactionFormat(&'static str),
}

impl From<DecodeError> for TransactionDecodeError {
    fn from(error: DecodeError) -> Self {
        TransactionDecodeError::Decode(error)
    }
}

impl std::fmt::Display for TransactionDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransactionDecodeError::Decode(error) => write!(f, "{error}"),
            TransactionDecodeError::InvalidTransactionFormat(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for TransactionDecodeError {}

#[derive(Debug)]
pub enum TransactionEncodeError {
    InvalidTransactionFormat(&'static str),
}

impl std::fmt::Display for TransactionEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransactionEncodeError::InvalidTransactionFormat(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for TransactionEncodeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huge_varint_counts_fail_without_oom() {
        // Forged v4 Sapling transaction with 33,554,432 vin / vout / spends / outputs / joinsplits.
        let max_compact: [u8; 5] = [0xfe, 0x00, 0x00, 0x00, 0x02];

        // 1. Huge vin count
        let mut raw_vin = vec![0x01, 0x00, 0x00, 0x00];
        raw_vin.extend_from_slice(&max_compact);
        assert!(Transaction::consensus_decode(&raw_vin).is_err());

        // 2. Huge JoinSplit count in v2 tx
        let mut raw_js = vec![
            0x02, 0x00, 0x00, 0x00, // version 2
            0x00, // 0 vin
            0x00, // 0 vout
            0x00, 0x00, 0x00, 0x00, // lock_time
        ];
        raw_js.extend_from_slice(&max_compact);
        assert!(Transaction::consensus_decode(&raw_js).is_err());

        // 3. Huge Sapling spend count in v4 overwintered tx
        let mut raw_spend = vec![
            0x04, 0x00, 0x00, 0x80, // v4 overwintered
            0x85, 0x20, 0x2f, 0x89, // SAPLING_VERSION_GROUP_ID
            0x00, // 0 vin
            0x00, // 0 vout
            0x00, 0x00, 0x00, 0x00, // lock_time
            0x00, 0x00, 0x00, 0x00, // expiry_height
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // value_balance
        ];
        raw_spend.extend_from_slice(&max_compact);
        assert!(Transaction::consensus_decode(&raw_spend).is_err());

        // 4. Huge FluxnodeDelegates starting key count
        let mut raw_del = vec![
            FluxnodeDelegates::INITIAL_VERSION,
            FluxnodeDelegates::UPDATE,
        ];
        raw_del.extend_from_slice(&max_compact);
        let mut dec = Decoder::new(&raw_del);
        assert!(FluxnodeDelegates::consensus_decode(&mut dec).is_err());
    }

    #[test]
    fn phgr_proof_prefix_validation_matches_cpp_proof_hpp() {
        let mut proof = [0u8; PHGR_PROOF_SIZE];
        for offset in [0, 33, 131, 164, 197, 230, 263] {
            proof[offset] = 0x02;
        }
        proof[66] = 0x0a;
        assert!(validate_phgr_proof_prefixes(&proof).is_ok());

        // Set low bit (y_lsb / y_gt = true) on every point: still valid.
        for offset in [0, 33, 131, 164, 197, 230, 263] {
            proof[offset] = 0x03;
        }
        proof[66] = 0x0b;
        assert!(validate_phgr_proof_prefixes(&proof).is_ok());

        // Invalid G1 prefix byte must fail.
        let mut bad_g1 = proof;
        bad_g1[131] = 0x04;
        assert!(validate_phgr_proof_prefixes(&bad_g1).is_err());

        // Invalid G2 prefix byte must fail.
        let mut bad_g2 = proof;
        bad_g2[66] = 0x02;
        assert!(validate_phgr_proof_prefixes(&bad_g2).is_err());
    }

    fn build_raw_v5_start(collateral_pubkey: &[u8], pubkey: &[u8]) -> Vec<u8> {
        let mut enc = Encoder::new();
        enc.write_u32_le(FLUXNODE_TX_VERSION as u32);
        enc.write_u8(FLUXNODE_START_TX_TYPE);
        OutPoint {
            hash: [0x11; 32],
            index: 1,
        }
        .consensus_encode(&mut enc);
        enc.write_var_bytes(collateral_pubkey);
        enc.write_var_bytes(pubkey);
        enc.write_u32_le(1_700_000_000);
        enc.write_var_bytes(&[0xaa; 65]);
        enc.into_inner()
    }

    #[test]
    fn fluxnode_start_cpubkey_normalization_matches_cpp() {
        let valid_col = vec![0x02u8; 33];
        let valid_uncompressed = vec![0x04u8; 65];

        // Reference tx with empty operator pubkey.
        let raw_empty = build_raw_v5_start(&valid_col, &[]);
        let tx_empty = Transaction::consensus_decode(&raw_empty).expect("empty operator pubkey ok");
        let empty_txid = tx_empty.txid().expect("empty txid");

        // 1. 66-byte pubkey (> PUBLIC_KEY_SIZE=65) skips bytes and normalizes to empty
        //    matching C++ CPubKey::Unserialize + Invalidate(), yielding identical txid.
        let raw_66 = build_raw_v5_start(&valid_col, &[0x02u8; 66]);
        let tx_66 = Transaction::consensus_decode(&raw_66).expect("66-byte pubkey normalizes");
        match tx_66.fluxnode.as_ref().expect("fluxnode") {
            FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => {
                assert_eq!(start.collateral_pubkey, valid_col);
                assert!(start.pubkey.is_empty());
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        assert_eq!(tx_66.txid().expect("66 txid"), empty_txid);

        // 2. Invalid prefix byte (outside {2, 3, 4, 6, 7}) normalizes to empty
        //    matching C++ CPubKey::GetLen(chHeader) == 0, yielding identical txid.
        let raw_bad_prefix = build_raw_v5_start(&valid_col, &[0x05u8; 33]);
        let tx_bad_prefix =
            Transaction::consensus_decode(&raw_bad_prefix).expect("invalid prefix normalizes");
        match tx_bad_prefix.fluxnode.as_ref().expect("fluxnode") {
            FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => assert!(start.pubkey.is_empty()),
            other => panic!("unexpected payload: {other:?}"),
        }
        assert_eq!(tx_bad_prefix.txid().expect("bad prefix txid"), empty_txid);

        // 3. 33-byte 0x04 header/length mismatch (GetLen(0x04)==65 != 33) must fail decode.
        let raw_mismatch_04 = build_raw_v5_start(&valid_col, &[0x04u8; 33]);
        assert!(matches!(
            Transaction::consensus_decode(&raw_mismatch_04),
            Err(TransactionDecodeError::Decode(DecodeError::InvalidData(
                "pubkey length does not match header byte"
            )))
        ));

        // 4. 65-byte 0x02 header/length mismatch (GetLen(0x02)==33 != 65) must fail decode.
        let raw_mismatch_02 = build_raw_v5_start(&valid_col, &[0x02u8; 65]);
        assert!(matches!(
            Transaction::consensus_decode(&raw_mismatch_02),
            Err(TransactionDecodeError::Decode(DecodeError::InvalidData(
                "pubkey length does not match header byte"
            )))
        ));

        // 5. Valid 65-byte uncompressed (0x04/0x06/0x07) roundtrips losslessly.
        let raw_65 = build_raw_v5_start(&valid_col, &valid_uncompressed);
        let tx_65 = Transaction::consensus_decode(&raw_65).expect("65-byte uncompressed ok");
        assert_eq!(tx_65.consensus_encode().expect("re-encode"), raw_65);

        // 6. In-memory tx with non-canonical pubkey never diverges in txid from C++ CPubKey::Set.
        let mut in_mem = tx_empty.clone();
        if let Some(FluxnodeTx::V5(FluxnodeTxV5::Start(ref mut start))) = in_mem.fluxnode {
            start.pubkey = vec![0x04u8; 33];
        }
        assert_eq!(in_mem.txid().expect("in-mem normalized txid"), empty_txid);
    }

    #[test]
    fn decode_cpubkey_all_prefixes_and_v6_delegates_match_cpp() {
        // Every valid compressed (0x02/0x03, 33 bytes) and uncompressed/hybrid (0x04/0x06/0x07,
        // 65 bytes) prefix roundtrips cleanly through decode_cpubkey.
        for (prefix, len) in [
            (0x02u8, 33usize),
            (0x03, 33),
            (0x04, 65),
            (0x06, 65),
            (0x07, 65),
        ] {
            let mut key = vec![0xab; len];
            key[0] = prefix;
            let mut enc = Encoder::new();
            enc.write_var_bytes(&key);
            let wire = enc.into_inner();
            let mut dec = Decoder::new(&wire);
            assert_eq!(decode_cpubkey(&mut dec).expect("valid cpubkey"), key);
            assert!(dec.is_empty());
        }

        // Valid prefix with mismatched length (including 1-byte truncated, 32, 34, 64) fails.
        for (prefix, bad_len) in [
            (0x02u8, 1usize),
            (0x02, 32),
            (0x02, 34),
            (0x03, 65),
            (0x04, 1),
            (0x04, 33),
            (0x06, 64),
            (0x07, 33),
        ] {
            let mut key = vec![0xcd; bad_len];
            key[0] = prefix;
            let mut enc = Encoder::new();
            enc.write_var_bytes(&key);
            let wire = enc.into_inner();
            let mut dec = Decoder::new(&wire);
            assert!(
                matches!(
                    decode_cpubkey(&mut dec),
                    Err(DecodeError::InvalidData(
                        "pubkey length does not match header byte"
                    ))
                ),
                "prefix 0x{prefix:02x} len {bad_len} must fail header/length check"
            );
        }

        // Invalid prefix or >65-byte slice normalizes to empty (matching C++ CPubKey::Unserialize
        // + Invalidate()) and advances the decoder past all wire bytes without desyncing.
        for raw in [
            vec![0x00u8; 1],
            vec![0x01u8; 33],
            vec![0x05u8; 65],
            vec![0x02u8; 66],
            vec![0x04u8; 128],
        ] {
            let mut enc = Encoder::new();
            enc.write_var_bytes(&raw);
            enc.write_u32_le(0xdead_beef);
            let wire = enc.into_inner();
            let mut dec = Decoder::new(&wire);
            assert!(decode_cpubkey(&mut dec)
                .expect("normalized empty")
                .is_empty());
            assert_eq!(dec.read_u32_le().expect("trailing u32"), 0xdead_beef);
        }

        // V6 Start with delegates uses the same CPubKey decoding for delegate pubkeys.
        let delegate_key = vec![0x03u8; 33];
        let mut enc = Encoder::new();
        enc.write_u32_le(FLUXNODE_TX_UPGRADEABLE_VERSION as u32);
        enc.write_u8(FLUXNODE_START_TX_TYPE);
        enc.write_i32_le(FLUXNODE_TX_TYPE_NORMAL_BIT | FLUXNODE_TX_FEATURE_DELEGATES_BIT);
        OutPoint {
            hash: [0x33; 32],
            index: 0,
        }
        .consensus_encode(&mut enc);
        enc.write_var_bytes(&[0x02u8; 33]);
        enc.write_var_bytes(&[0x06u8; 65]);
        enc.write_u32_le(1_700_000_200);
        enc.write_var_bytes(&[0xbb; 65]);
        enc.write_u8(1); // using_delegates = true
        enc.write_u8(FluxnodeDelegates::INITIAL_VERSION);
        enc.write_u8(FluxnodeDelegates::UPDATE);
        enc.write_varint(2);
        enc.write_var_bytes(&delegate_key);
        enc.write_var_bytes(&[0x05u8; 33]); // invalid prefix normalizes to empty
        let wire = enc.into_inner();

        let tx = Transaction::consensus_decode(&wire).expect("decode v6 start with delegates");
        match tx.fluxnode.as_ref().expect("fluxnode") {
            FluxnodeTx::V6(FluxnodeTxV6::Start(start)) => {
                let delegates = start.delegates.as_ref().expect("delegates");
                assert_eq!(delegates.delegate_starting_keys.len(), 2);
                assert_eq!(delegates.delegate_starting_keys[0], delegate_key);
                assert!(delegates.delegate_starting_keys[1].is_empty());
            }
            other => panic!("expected v6 start, got {other:?}"),
        }
    }

    #[test]
    fn confirm_tx_preserves_non_utf8_ip_bytes_across_roundtrip_and_txid() {
        let raw_ip = vec![
            b'1', b'2', b'7', b'.', 0xff, 0xfe, b':', b'1', b'6', b'1', b'2', b'5',
        ];

        for version in [FLUXNODE_TX_VERSION, FLUXNODE_TX_UPGRADEABLE_VERSION] {
            let mut enc = Encoder::new();
            enc.write_u32_le(version as u32);
            enc.write_u8(FLUXNODE_CONFIRM_TX_TYPE);
            OutPoint {
                hash: [0x22; 32],
                index: 3,
            }
            .consensus_encode(&mut enc);
            enc.write_u32_le(1_700_000_100);
            enc.write_u8(2);
            enc.write_u32_le(1_700_000_110);
            enc.write_u8(0);
            enc.write_var_bytes(&raw_ip);
            let preimage_no_sigs = enc.into_inner();

            let mut full_enc = Encoder::new();
            full_enc.write_bytes(&preimage_no_sigs);
            full_enc.write_var_bytes(&[0x11; 65]);
            full_enc.write_var_bytes(&[0x22; 65]);
            let full_wire = full_enc.into_inner();

            let decoded =
                Transaction::consensus_decode(&full_wire).expect("decode non-utf8 confirm ip");
            let confirm = match decoded.fluxnode.as_ref().expect("fluxnode") {
                FluxnodeTx::V5(FluxnodeTxV5::Confirm(c))
                | FluxnodeTx::V6(FluxnodeTxV6::Confirm(c)) => c,
                other => panic!("expected confirm, got {other:?}"),
            };
            assert_eq!(confirm.ip_bytes(), raw_ip.as_slice());
            assert_eq!(confirm.ip_raw.as_deref(), Some(raw_ip.as_slice()));
            assert!(confirm.ip.contains('\u{fffd}'));
            assert_eq!(decoded.consensus_encode().expect("re-encode"), full_wire);
            assert_eq!(
                decoded
                    .consensus_encode_for_hash()
                    .expect("encode for hash"),
                preimage_no_sigs
            );
            assert_eq!(decoded.txid().expect("txid"), sha256d(&preimage_no_sigs));
        }
    }
}
