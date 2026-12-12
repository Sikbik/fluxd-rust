//! PON header validation.

use std::collections::HashSet;
use std::sync::OnceLock;

use fluxd_consensus::params::{hash256_from_hex, ConsensusParams, Network};
use fluxd_primitives::block::BlockHeader;
use fluxd_primitives::encoding::Decoder;
use fluxd_primitives::outpoint::OutPoint;
use primitive_types::U256;
use secp256k1::{ecdsa::Signature, Message, PublicKey, Secp256k1, VerifyOnly};

use crate::slot::{get_slot_number, pon_hash};

static SECP256K1_VERIFY: OnceLock<Secp256k1<VerifyOnly>> = OnceLock::new();

fn secp256k1_verify() -> &'static Secp256k1<VerifyOnly> {
    SECP256K1_VERIFY.get_or_init(Secp256k1::verification_only)
}

pub const MAX_BLOCK_SIG_SIZE: usize = 73;
pub const MAX_EMERGENCY_BLOCK_SIG_SIZE: usize = 512;

#[derive(Debug)]
pub enum PonError {
    InvalidHeader(&'static str),
    /// Non-hash-committed signature error (mirrors C++ `fSignatureFailure`).
    /// Must never permanently mark a block hash as `STATUS_FAILED`.
    SignatureFailure(&'static str),
}

impl PonError {
    pub fn is_signature_failure(&self) -> bool {
        matches!(self, PonError::SignatureFailure(_))
    }
}

impl std::fmt::Display for PonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PonError::InvalidHeader(message) => write!(f, "{message}"),
            PonError::SignatureFailure(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for PonError {}

pub fn validate_pon_header(
    header: &BlockHeader,
    height: i32,
    params: &ConsensusParams,
) -> Result<(), PonError> {
    if header.nodes_collateral == OutPoint::null() {
        return Err(PonError::InvalidHeader(
            "pon header missing collateral outpoint",
        ));
    }

    let emergency = is_emergency_block(header, params);
    let max_sig_size = if emergency {
        MAX_EMERGENCY_BLOCK_SIG_SIZE
    } else {
        MAX_BLOCK_SIG_SIZE
    };
    if header.block_sig.len() > max_sig_size {
        return Err(PonError::SignatureFailure(
            "pon block signature exceeds maximum size",
        ));
    }

    if emergency {
        if !is_emergency_allowed(height, params) {
            return Err(PonError::InvalidHeader("emergency block not allowed"));
        }
        return validate_emergency_signatures(header, params);
    }

    if header.block_sig.is_empty() && !is_testnet_bypass(header, params) {
        return Err(PonError::SignatureFailure("pon header missing signature"));
    }

    let slot = get_slot_number(header.time as i64, params.genesis_time, params);
    let hash = pon_hash(&header.nodes_collateral, &header.prev_block, slot);
    check_proof_of_node(&hash, header.bits, height, params)
}

pub fn validate_pon_signature(
    header: &BlockHeader,
    params: &ConsensusParams,
    pubkey_bytes: &[u8],
) -> Result<(), PonError> {
    if is_pon_signature_bypass(header, params) {
        return Ok(());
    }
    if header.block_sig.is_empty() {
        return Err(PonError::SignatureFailure("pon header missing signature"));
    }
    if header.block_sig.len() > MAX_BLOCK_SIG_SIZE {
        return Err(PonError::SignatureFailure(
            "pon block signature exceeds maximum size",
        ));
    }

    let pubkey = PublicKey::from_slice(pubkey_bytes)
        .map_err(|_| PonError::SignatureFailure("invalid pubkey"))?;
    let mut sig = Signature::from_der(&header.block_sig)
        .map_err(|_| PonError::SignatureFailure("invalid pon signature"))?;
    // Mirror C++ CPubKey::Verify (pubkey.cpp:36): libsecp256k1 requires low-S for verify,
    // while Flux consensus accepts normalized high-S DER block signatures.
    sig.normalize_s();
    let msg = Message::from_digest_slice(&header.hash())
        .map_err(|_| PonError::InvalidHeader("invalid pon hash"))?;
    secp256k1_verify()
        .verify_ecdsa(&msg, &sig, &pubkey)
        .map_err(|_| PonError::SignatureFailure("pon signature verification failed"))
}

pub fn check_proof_of_node(
    hash: &fluxd_consensus::Hash256,
    bits: u32,
    height: i32,
    params: &ConsensusParams,
) -> Result<(), PonError> {
    if params.network == Network::Regtest {
        return Ok(());
    }

    let target = fluxd_pow::difficulty::compact_to_u256(bits)
        .map_err(|_| PonError::InvalidHeader("invalid pon target"))?;

    if target.is_zero() {
        return Err(PonError::InvalidHeader("pon target is zero"));
    }

    let activation_height = params.pon_schedule_origin();
    let max_target = if height > 0 {
        if height >= activation_height + params.pon_difficulty_window as i32 {
            U256::from_little_endian(&params.pon_limit)
        } else {
            U256::from_little_endian(&params.pon_start_limit)
        }
    } else {
        let limit = U256::from_little_endian(&params.pon_limit);
        let start = U256::from_little_endian(&params.pon_start_limit);
        if limit > start {
            limit
        } else {
            start
        }
    };

    if target > max_target {
        return Err(PonError::InvalidHeader("pon target above limit"));
    }

    let hash_value = U256::from_little_endian(hash);
    if hash_value > target {
        return Err(PonError::InvalidHeader("pon hash does not meet target"));
    }

    Ok(())
}

pub fn is_emergency_block(header: &BlockHeader, params: &ConsensusParams) -> bool {
    header.is_pon()
        && header.nodes_collateral.hash == params.emergency.collateral_hash
        && header.nodes_collateral.index == 0
}

pub fn is_testnet_bypass(header: &BlockHeader, params: &ConsensusParams) -> bool {
    if params.network != Network::Testnet && params.network != Network::Regtest {
        return false;
    }
    let Ok(bypass_hash) =
        hash256_from_hex("0x544553544e4f4400000000000000000000000000000000000000000000000000")
    else {
        return false;
    };
    header.nodes_collateral.hash == bypass_hash && header.nodes_collateral.index == 0
}

pub fn is_pon_signature_bypass(header: &BlockHeader, params: &ConsensusParams) -> bool {
    is_emergency_block(header, params) || is_testnet_bypass(header, params)
}

fn is_emergency_allowed(height: i32, params: &ConsensusParams) -> bool {
    params.pon_blocks_active(height)
}

fn validate_emergency_signatures(
    header: &BlockHeader,
    params: &ConsensusParams,
) -> Result<(), PonError> {
    if header.block_sig.is_empty() {
        return Err(PonError::SignatureFailure("pon header missing signature"));
    }
    if header.block_sig.len() > MAX_EMERGENCY_BLOCK_SIG_SIZE {
        return Err(PonError::SignatureFailure(
            "emergency block signature payload exceeds maximum size",
        ));
    }

    let max_sigs = params.emergency.public_keys.len();
    let signatures = decode_multisig(&header.block_sig, max_sigs)?;
    if signatures.len() > max_sigs {
        return Err(PonError::SignatureFailure(
            "emergency block has too many signatures",
        ));
    }
    let min_required = params.emergency.min_signatures.max(0) as usize;
    if signatures.len() < min_required {
        return Err(PonError::SignatureFailure(
            "emergency block has insufficient signatures",
        ));
    }

    if params.network == Network::Regtest {
        return Ok(());
    }

    let pubkeys = parse_emergency_pubkeys(params)?;
    if pubkeys.is_empty() {
        return Err(PonError::InvalidHeader(
            "emergency block missing valid pubkeys",
        ));
    }

    let msg = Message::from_digest_slice(&header.hash())
        .map_err(|_| PonError::InvalidHeader("invalid emergency block hash"))?;
    let secp = secp256k1_verify();
    let mut used_keys: HashSet<usize> = HashSet::new();
    let mut valid = 0usize;

    for sig_bytes in signatures {
        if sig_bytes.len() > MAX_BLOCK_SIG_SIZE {
            return Err(PonError::SignatureFailure(
                "emergency block contains oversized signature",
            ));
        }
        let mut sig = match Signature::from_der(&sig_bytes) {
            Ok(sig) => sig,
            Err(_) => continue,
        };
        sig.normalize_s();
        for (index, pubkey) in pubkeys.iter().enumerate() {
            if used_keys.contains(&index) {
                continue;
            }
            if secp.verify_ecdsa(&msg, &sig, pubkey).is_ok() {
                used_keys.insert(index);
                valid += 1;
                break;
            }
        }
        if valid >= min_required {
            return Ok(());
        }
    }

    Err(PonError::SignatureFailure(
        "emergency block signature verification failed",
    ))
}

fn parse_emergency_pubkeys(params: &ConsensusParams) -> Result<Vec<PublicKey>, PonError> {
    let mut keys = Vec::new();
    for key in params.emergency.public_keys {
        let bytes = hex_to_bytes(key)?;
        if let Ok(pubkey) = PublicKey::from_slice(&bytes) {
            keys.push(pubkey);
        }
    }
    Ok(keys)
}

/// Mirrors C++ `DecodeMultiSig` (`src/emergencyblock.cpp:33-49`) and
/// `Unserialize(CDataStream, std::vector<std::vector<unsigned char>>)` (`src/serialize.h:732-763`):
/// - Ignores trailing bytes after the declared signature entries.
/// - Preserves the declared signature count on truncated reads (leaving unread
///   entries empty) while capping allocations to `max_sigs`.
fn decode_multisig(bytes: &[u8], max_sigs: usize) -> Result<Vec<Vec<u8>>, PonError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut decoder = Decoder::new(bytes);
    let count = match decoder.read_varint() {
        Ok(count) => count,
        // C++ `ReadCompactSize` throws before `v.resize`, leaving `vSigs` empty.
        Err(_) => return Ok(Vec::new()),
    };
    let Ok(count) = usize::try_from(count) else {
        return Err(PonError::SignatureFailure(
            "emergency block has too many signatures",
        ));
    };
    if count > max_sigs {
        // C++ resizes in chunks up to `5_000_000 / sizeof(vector<u8>)`, which always
        // exceeds `max_sigs` for authorized emergency key sets before reading elements.
        return Err(PonError::SignatureFailure(
            "emergency block has too many signatures",
        ));
    }
    let mut sigs = vec![Vec::new(); count];
    for slot in &mut sigs {
        let Ok(sig_len) = decoder.read_varint() else {
            break;
        };
        let Ok(sig_len) = usize::try_from(sig_len) else {
            break;
        };
        if sig_len > decoder.remaining() {
            // C++ `Unserialize_impl` for `vector<unsigned char>` resizes before
            // `is.read` throws EOF; preserve oversized-signature rejection (>73B)
            // without allocating arbitrarily large buffers.
            if sig_len > MAX_BLOCK_SIG_SIZE {
                *slot = vec![0u8; MAX_BLOCK_SIG_SIZE + 1];
            }
            break;
        }
        match decoder.read_bytes(sig_len) {
            Ok(sig) => *slot = sig.to_vec(),
            Err(_) => break,
        }
    }
    Ok(sigs)
}

fn hex_to_bytes(input: &str) -> Result<Vec<u8>, PonError> {
    let mut hex = input.trim();
    if let Some(stripped) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
        hex = stripped;
    }
    if hex.len() % 2 == 1 {
        return Err(PonError::InvalidHeader("invalid hex pubkey"));
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for i in (0..hex.len()).step_by(2) {
        let byte = u8::from_str_radix(&hex[i..i + 2], 16)
            .map_err(|_| PonError::InvalidHeader("invalid hex pubkey"))?;
        bytes.push(byte);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::params::{consensus_params, ConsensusParams, EmergencyParams, Network};
    use fluxd_consensus::upgrades::UpgradeIndex;
    use fluxd_primitives::block::{BlockHeader, PON_VERSION};
    use fluxd_primitives::encoding::Encoder;
    use secp256k1::SecretKey;

    const TEST_EMERGENCY_PUBKEYS: [&str; 2] = [
        "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
    ];

    fn make_test_secret_key(last_byte: u8) -> SecretKey {
        let mut bytes = [0u8; 32];
        bytes[31] = last_byte;
        SecretKey::from_slice(&bytes).expect("secret key")
    }

    fn make_emergency_header(params: &ConsensusParams) -> BlockHeader {
        BlockHeader {
            version: PON_VERSION,
            prev_block: [0x22; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x1d00ffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: params.emergency.collateral_hash,
                index: 0,
            },
            block_sig: Vec::new(),
        }
    }

    fn encode_multisig(signatures: &[Vec<u8>]) -> Vec<u8> {
        let mut encoder = Encoder::new();
        encoder.write_varint(signatures.len() as u64);
        for sig in signatures {
            encoder.write_var_bytes(sig);
        }
        encoder.into_inner()
    }

    #[test]
    fn regtest_emergency_rules_require_an_active_pon_block() {
        let mut params = consensus_params(Network::Regtest);
        assert!(!is_emergency_allowed(1, &params));
        params.regtest_pon = true;
        assert!(!is_emergency_allowed(0, &params));
        assert!(is_emergency_allowed(1, &params));
    }

    #[test]
    fn check_proof_of_node_accepts_small_hash_under_limit() {
        let params = consensus_params(Network::Mainnet);
        let activation = params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
        let height = activation + params.pon_difficulty_window as i32 + 1;
        let bits = fluxd_pow::difficulty::target_to_compact(&params.pon_limit);

        let easy_hash = [0u8; 32];
        check_proof_of_node(&easy_hash, bits, height, &params).expect("proof ok");

        let hard_hash = [0xff; 32];
        let err = check_proof_of_node(&hard_hash, bits, height, &params).expect_err("proof fails");
        match err {
            PonError::InvalidHeader(message) => {
                assert_eq!(message, "pon hash does not meet target")
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn check_proof_of_node_rejects_target_above_start_limit_during_initial_window() {
        let params = consensus_params(Network::Mainnet);
        let activation = params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
        let height = activation;
        let bits = fluxd_pow::difficulty::target_to_compact(&params.pon_limit);

        let hash = [0u8; 32];
        let err = check_proof_of_node(&hash, bits, height, &params).expect_err("too easy");
        match err {
            PonError::InvalidHeader(message) => assert_eq!(message, "pon target above limit"),
            other => panic!("unexpected error: {other}"),
        }
    }

    fn negate_der_signature_s(der: &[u8]) -> Vec<u8> {
        const ORDER: [u8; 32] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFE, 0xBA, 0xAE, 0xDC, 0xE6, 0xAF, 0x48, 0xA0, 0x3B, 0xBF, 0xD2, 0x5E, 0x8C,
            0xD0, 0x36, 0x41, 0x41,
        ];
        assert_eq!(der[0], 0x30);
        let r_len = der[3] as usize;
        let r = &der[4..4 + r_len];
        let s_len = der[5 + r_len] as usize;
        let s_raw = &der[6 + r_len..6 + r_len + s_len];
        let mut s_padded = [0u8; 32];
        let s_trimmed = if s_raw.len() == 33 && s_raw[0] == 0x00 {
            &s_raw[1..]
        } else {
            s_raw
        };
        s_padded[32 - s_trimmed.len()..].copy_from_slice(s_trimmed);
        let mut neg = [0u8; 32];
        let mut borrow = 0i16;
        for i in (0..32).rev() {
            let diff = (ORDER[i] as i16) - (s_padded[i] as i16) - borrow;
            if diff < 0 {
                neg[i] = (diff + 256) as u8;
                borrow = 1;
            } else {
                neg[i] = diff as u8;
                borrow = 0;
            }
        }
        let first_nz = neg.iter().position(|&b| b != 0).unwrap_or(31);
        let mut s_out = Vec::with_capacity(33);
        if (neg[first_nz] & 0x80) != 0 {
            s_out.push(0x00);
        }
        s_out.extend_from_slice(&neg[first_nz..]);

        let mut out = Vec::with_capacity(6 + r.len() + s_out.len());
        out.push(0x30);
        out.push((4 + r.len() + s_out.len()) as u8);
        out.push(0x02);
        out.push(r.len() as u8);
        out.extend_from_slice(r);
        out.push(0x02);
        out.push(s_out.len() as u8);
        out.extend_from_slice(&s_out);
        out
    }

    #[test]
    fn validate_pon_signature_accepts_valid_and_high_s_signature() {
        let params = consensus_params(Network::Mainnet);

        let secret = make_test_secret_key(3);
        let secp = Secp256k1::signing_only();
        let pubkey = PublicKey::from_secret_key(&secp, &secret);

        let mut header = BlockHeader {
            version: PON_VERSION,
            prev_block: [0x11; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_001,
            bits: 0x1d00ffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [0x33; 32],
                index: 5,
            },
            block_sig: Vec::new(),
        };

        let msg = Message::from_digest_slice(&header.hash()).expect("msg");
        let sig = secp.sign_ecdsa(&msg, &secret).serialize_der().to_vec();
        header.block_sig = sig.clone();

        validate_pon_signature(&header, &params, &pubkey.serialize()).expect("signature ok");

        // High-S DER signature must also verify (matches C++ CPubKey::Verify normalize_s).
        header.block_sig = negate_der_signature_s(&sig);
        validate_pon_signature(&header, &params, &pubkey.serialize()).expect("high-S signature ok");

        // Oversized regular PON signature (>73B) must be rejected as SignatureFailure.
        header.block_sig = vec![0x30; MAX_BLOCK_SIG_SIZE + 1];
        let err = validate_pon_signature(&header, &params, &pubkey.serialize())
            .expect_err("oversized sig");
        assert!(err.is_signature_failure());

        header.block_sig = sig;
        let other_secret = make_test_secret_key(4);
        let other_pubkey = PublicKey::from_secret_key(&secp, &other_secret);
        let err = validate_pon_signature(&header, &params, &other_pubkey.serialize())
            .expect_err("wrong pubkey");
        match err {
            PonError::SignatureFailure(message) => {
                assert_eq!(message, "pon signature verification failed")
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn emergency_block_requires_activation_height_bounds_and_valid_multisig() {
        let mut params = consensus_params(Network::Regtest);
        params.network = Network::Mainnet;
        params.emergency = EmergencyParams {
            public_keys: &TEST_EMERGENCY_PUBKEYS,
            collateral_hash: [0x11; 32],
            min_signatures: 2,
        };
        params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 100;

        let mut header = make_emergency_header(&params);
        let msg = Message::from_digest_slice(&header.hash()).expect("msg");

        let sk1 = make_test_secret_key(1);
        let sk2 = make_test_secret_key(2);
        let secp = Secp256k1::signing_only();

        let sig1 = secp.sign_ecdsa(&msg, &sk1).serialize_der().to_vec();
        let sig2 = secp.sign_ecdsa(&msg, &sk2).serialize_der().to_vec();

        header.block_sig = encode_multisig(&[sig1.clone(), sig2.clone()]);
        validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect("emergency ok");

        // High-S emergency signature must also verify.
        header.block_sig = encode_multisig(&[negate_der_signature_s(&sig1), sig2.clone()]);
        validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect("high-S emergency ok");

        let err = validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height - 1,
            &params,
        )
        .expect_err("emergency too early");
        match err {
            PonError::InvalidHeader(message) => assert_eq!(message, "emergency block not allowed"),
            other => panic!("unexpected error: {other}"),
        }

        header.block_sig = encode_multisig(std::slice::from_ref(&sig1));
        let err = validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect_err("insufficient signatures");
        match err {
            PonError::SignatureFailure(message) => {
                assert_eq!(message, "emergency block has insufficient signatures")
            }
            other => panic!("unexpected error: {other}"),
        }

        // More signatures than authorized keys must fail early.
        header.block_sig = encode_multisig(&[sig1.clone(), sig2.clone(), sig1.clone()]);
        let err = validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect_err("too many signatures");
        match err {
            PonError::SignatureFailure(message) => {
                assert_eq!(message, "emergency block has too many signatures")
            }
            other => panic!("unexpected error: {other}"),
        }

        // Oversized individual signature (>73B) must fail.
        header.block_sig = encode_multisig(&[vec![0x30; MAX_BLOCK_SIG_SIZE + 1], sig2]);
        let err = validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect_err("oversized individual sig");
        assert!(err.is_signature_failure());

        // Oversized emergency payload (>512B) must fail before decoding.
        header.block_sig = vec![0xaa; MAX_EMERGENCY_BLOCK_SIG_SIZE + 1];
        let err = validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect_err("oversized emergency payload");
        assert!(err.is_signature_failure());

        // Huge varint count in decode_multisig must fail without OOM.
        header.block_sig = vec![0xfe, 0x00, 0x00, 0x00, 0x02];
        let err = validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect_err("forged varint count");
        assert!(err.is_signature_failure());

        header.block_sig = encode_multisig(&[sig1.clone(), sig1]);
        let err = validate_pon_header(
            &header,
            params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height,
            &params,
        )
        .expect_err("duplicate key");
        match err {
            PonError::SignatureFailure(message) => {
                assert_eq!(message, "emergency block signature verification failed")
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn testnet_bypass_accepts_empty_block_sig() {
        let params = consensus_params(Network::Regtest);
        let bypass_hash =
            hash256_from_hex("0x544553544e4f4400000000000000000000000000000000000000000000000000")
                .expect("bypass hash");
        let header = BlockHeader {
            version: PON_VERSION,
            prev_block: [0x11; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: params.genesis_time as u32 + 60,
            bits: 0x207fffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: bypass_hash,
                index: 0,
            },
            block_sig: Vec::new(),
        };
        assert!(is_testnet_bypass(&header, &params));
        validate_pon_header(&header, 10, &params).expect("bypass header ok");
        validate_pon_signature(&header, &params, &[]).expect("bypass sig ok");
    }

    #[test]
    fn emergency_multisig_decode_matches_cpp_trailing_bytes_and_truncation() {
        const THREE_KEYS: [&str; 3] = [
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
            "02f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9",
        ];
        let mut params = consensus_params(Network::Regtest);
        params.network = Network::Mainnet;
        params.emergency = EmergencyParams {
            public_keys: &THREE_KEYS,
            collateral_hash: [0x11; 32],
            min_signatures: 2,
        };
        params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 100;

        let mut header = make_emergency_header(&params);
        let msg = Message::from_digest_slice(&header.hash()).expect("msg");
        let secp = Secp256k1::signing_only();
        let sig1 = secp
            .sign_ecdsa(&msg, &make_test_secret_key(1))
            .serialize_der()
            .to_vec();
        let sig2 = secp
            .sign_ecdsa(&msg, &make_test_secret_key(2))
            .serialize_der()
            .to_vec();

        // 1. Trailing bytes after declared signatures MUST be ignored (C++ DecodeMultiSig parity).
        let mut with_trailing = encode_multisig(&[sig1.clone(), sig2.clone()]);
        with_trailing.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x00, 0x42]);
        assert!(with_trailing.len() <= MAX_EMERGENCY_BLOCK_SIG_SIZE);
        header.block_sig = with_trailing;
        validate_pon_header(&header, 100, &params)
            .expect("trailing bytes in emergency multisig must be ignored");

        // 2. Declared count = 3 with 2 valid signatures followed by truncated 3rd entry:
        //    C++ resizes vector to 3 before throwing EOF on entry 2, so min=2 passes.
        let mut truncated_third = Encoder::new();
        truncated_third.write_varint(3);
        truncated_third.write_var_bytes(&sig1);
        truncated_third.write_var_bytes(&sig2);
        truncated_third.write_varint(70); // claims 70 bytes for 3rd sig
        truncated_third.write_bytes(&[0x30, 0x44]); // truncated
        let truncated_bytes = truncated_third.into_inner();
        let decoded = decode_multisig(&truncated_bytes, THREE_KEYS.len()).expect("decode ok");
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], sig1);
        assert_eq!(decoded[1], sig2);
        assert!(decoded[2].is_empty());
        header.block_sig = truncated_bytes.clone();
        validate_pon_header(&header, 100, &params)
            .expect("2 valid sigs with truncated 3rd entry must satisfy 2-of-3");

        // 3. Same truncated 3rd entry MUST fail when min_signatures == 3.
        params.emergency.min_signatures = 3;
        let err = validate_pon_header(&header, 100, &params)
            .expect_err("truncated 3rd entry cannot satisfy 3-of-3");
        assert!(err.is_signature_failure());

        // 4. Truncated entry claiming > MAX_BLOCK_SIG_SIZE bytes before threshold is met MUST fail.
        params.emergency.min_signatures = 2;
        let mut truncated_oversized = Encoder::new();
        truncated_oversized.write_varint(2);
        truncated_oversized.write_varint((MAX_BLOCK_SIG_SIZE + 1) as u64);
        truncated_oversized.write_bytes(&[0x30, 0x44]);
        header.block_sig = truncated_oversized.into_inner();
        let err = validate_pon_header(&header, 100, &params)
            .expect_err("truncated oversized sig must fail");
        match err {
            PonError::SignatureFailure(message) => {
                assert_eq!(message, "emergency block contains oversized signature");
            }
            other => panic!("unexpected error: {other}"),
        }

        // 5. Truncated payload right after count varint preserves declared count on regtest
        //    and fails signature verification on mainnet.
        header.block_sig = vec![0x02];
        let err = validate_pon_header(&header, 100, &params)
            .expect_err("empty entries must fail on mainnet");
        assert!(err.is_signature_failure());
        params.network = Network::Regtest;
        validate_pon_header(&header, 100, &params)
            .expect("regtest bypass uses declared count parity");
    }
}
