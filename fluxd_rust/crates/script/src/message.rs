//! Bitcoin-style signed message helpers (used by fluxnode transactions and RPC parity).

use fluxd_consensus::constants::SIGNED_MESSAGE_MAGIC;
use fluxd_consensus::Hash256;
use fluxd_primitives::hash::sha256d_chunks;
use secp256k1::ecdsa::{RecoverableSignature, RecoveryId};
use secp256k1::Message;

use crate::secp::secp256k1_verify;

/// Stack-allocated compressed (33-byte) or uncompressed (65-byte) secp256k1 pubkey
/// recovered from a compact Bitcoin/Flux signed message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveredPubkey {
    bytes: [u8; 65],
    len: u8,
}

impl RecoveredPubkey {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

#[derive(Debug)]
pub enum SignedMessageError {
    InvalidPubkey,
    InvalidSignature,
    InvalidRecoveryId,
    InvalidMessage,
    RecoverFailed,
    PubkeyMismatch,
}

impl std::fmt::Display for SignedMessageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SignedMessageError::InvalidPubkey => write!(f, "invalid pubkey"),
            SignedMessageError::InvalidSignature => write!(f, "invalid signature"),
            SignedMessageError::InvalidRecoveryId => write!(f, "invalid recovery id"),
            SignedMessageError::InvalidMessage => write!(f, "invalid message"),
            SignedMessageError::RecoverFailed => write!(f, "failed to recover pubkey"),
            SignedMessageError::PubkeyMismatch => write!(f, "pubkey mismatch"),
        }
    }
}

impl std::error::Error for SignedMessageError {}

#[inline]
fn encode_varint_stack(value: usize, buf: &mut [u8; 9]) -> usize {
    let value = value as u64;
    if value < 0xfd {
        buf[0] = value as u8;
        1
    } else if value <= 0xffff {
        buf[0] = 0xfd;
        buf[1..3].copy_from_slice(&(value as u16).to_le_bytes());
        3
    } else if value <= 0xffff_ffff {
        buf[0] = 0xfe;
        buf[1..5].copy_from_slice(&(value as u32).to_le_bytes());
        5
    } else {
        buf[0] = 0xff;
        buf[1..9].copy_from_slice(&value.to_le_bytes());
        9
    }
}

pub fn signed_message_hash(message: &[u8]) -> Hash256 {
    let magic = SIGNED_MESSAGE_MAGIC.as_bytes();
    let mut magic_len = [0u8; 9];
    let magic_len_n = encode_varint_stack(magic.len(), &mut magic_len);
    let mut msg_len = [0u8; 9];
    let msg_len_n = encode_varint_stack(message.len(), &mut msg_len);
    sha256d_chunks(&[
        &magic_len[..magic_len_n],
        magic,
        &msg_len[..msg_len_n],
        message,
    ])
}

pub fn verify_signed_message(
    expected_pubkey: &[u8],
    signature: &[u8],
    message: &[u8],
) -> Result<(), SignedMessageError> {
    if expected_pubkey.is_empty() {
        return Err(SignedMessageError::InvalidPubkey);
    }
    // Mirror C++ CObfuScationSigner::VerifyMessage / CPubKey::RecoverCompact:
    // recover the public key using the signature's rec_id and compression flag
    // (which also naturally accepts high-S compact signatures) and compare.
    let recovered = recover_signed_message_pubkey_bytes(signature, message)?;
    if recovered.as_slice() != expected_pubkey {
        return Err(SignedMessageError::PubkeyMismatch);
    }
    Ok(())
}

pub fn recover_signed_message_pubkey_bytes(
    signature: &[u8],
    message: &[u8],
) -> Result<RecoveredPubkey, SignedMessageError> {
    let (recoverable, compressed) = decode_compact_signature(signature)?;
    let digest = signed_message_hash(message);
    let msg =
        Message::from_digest_slice(&digest).map_err(|_| SignedMessageError::InvalidMessage)?;
    let pubkey = secp256k1_verify()
        .recover_ecdsa(&msg, &recoverable)
        .map_err(|_| SignedMessageError::RecoverFailed)?;
    let mut bytes = [0u8; 65];
    let len = if compressed {
        let ser = pubkey.serialize();
        bytes[..33].copy_from_slice(&ser);
        33u8
    } else {
        let ser = pubkey.serialize_uncompressed();
        bytes.copy_from_slice(&ser);
        65u8
    };
    Ok(RecoveredPubkey { bytes, len })
}

pub fn recover_signed_message_pubkey(
    signature: &[u8],
    message: &[u8],
) -> Result<Vec<u8>, SignedMessageError> {
    recover_signed_message_pubkey_bytes(signature, message).map(|pk| pk.as_slice().to_vec())
}

fn decode_compact_signature(
    signature: &[u8],
) -> Result<(RecoverableSignature, bool), SignedMessageError> {
    if signature.len() != 65 {
        return Err(SignedMessageError::InvalidSignature);
    }
    // Mirror C++ CPubKey::RecoverCompact:
    //   int recid = (vchSig[0] - 27) & 3;
    //   bool fComp = ((vchSig[0] - 27) & 4) != 0;
    let flags = signature[0].wrapping_sub(27);
    let recovery = flags & 3;
    let compressed = (flags & 4) != 0;
    let rec_id =
        RecoveryId::from_i32(recovery as i32).map_err(|_| SignedMessageError::InvalidRecoveryId)?;
    let sig = RecoverableSignature::from_compact(&signature[1..65], rec_id)
        .map_err(|_| SignedMessageError::InvalidSignature)?;
    Ok((sig, compressed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use secp256k1::ecdsa::RecoverableSignature;
    use secp256k1::Secp256k1;
    use secp256k1::SecretKey;

    fn encode_compact(sig: &RecoverableSignature, compressed: bool) -> [u8; 65] {
        let (rec_id, bytes) = sig.serialize_compact();
        let mut out = [0u8; 65];
        let header = 27u8 + (rec_id.to_i32() as u8) + if compressed { 4 } else { 0 };
        out[0] = header;
        out[1..].copy_from_slice(&bytes);
        out
    }

    #[test]
    fn verify_signed_message_accepts_valid_compact_signature() {
        let secp = Secp256k1::signing_only();
        let secret = SecretKey::from_slice(&[1u8; 32]).expect("secret");
        let pubkey = secp256k1::PublicKey::from_secret_key(&secp, &secret);

        let message = b"hello";
        let digest = signed_message_hash(message);
        let msg = Message::from_digest_slice(&digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&msg, &secret);
        let sig_bytes = encode_compact(&sig, true);

        verify_signed_message(&pubkey.serialize(), &sig_bytes, message).expect("verify ok");
        let err = verify_signed_message(&pubkey.serialize_uncompressed(), &sig_bytes, message)
            .unwrap_err();
        assert!(matches!(err, SignedMessageError::PubkeyMismatch));
    }

    #[test]
    fn recover_signed_message_pubkey_matches_compact_header() {
        let secp = Secp256k1::signing_only();
        let secret = SecretKey::from_slice(&[1u8; 32]).expect("secret");
        let pubkey = secp256k1::PublicKey::from_secret_key(&secp, &secret);

        let message = b"hello";
        let digest = signed_message_hash(message);
        let msg = Message::from_digest_slice(&digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&msg, &secret);

        let sig_compact = encode_compact(&sig, true);
        let recovered = recover_signed_message_pubkey(&sig_compact, message).expect("recover");
        assert_eq!(recovered, pubkey.serialize().to_vec());

        let sig_uncompressed = encode_compact(&sig, false);
        let recovered = recover_signed_message_pubkey(&sig_uncompressed, message).expect("recover");
        assert_eq!(recovered, pubkey.serialize_uncompressed().to_vec());
    }

    fn negate_secp256k1_scalar(s: &[u8]) -> [u8; 32] {
        const ORDER: [u8; 32] = [
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, 0xFE, 0xBA, 0xAE, 0xDC, 0xE6, 0xAF, 0x48, 0xA0, 0x3B, 0xBF, 0xD2, 0x5E, 0x8C,
            0xD0, 0x36, 0x41, 0x41,
        ];
        let mut out = [0u8; 32];
        let mut borrow = 0i16;
        for i in (0..32).rev() {
            let diff = (ORDER[i] as i16) - (s[i] as i16) - borrow;
            if diff < 0 {
                out[i] = (diff + 256) as u8;
                borrow = 1;
            } else {
                out[i] = diff as u8;
                borrow = 0;
            }
        }
        out
    }

    #[test]
    fn verify_signed_message_enforces_rec_id_and_accepts_high_s() {
        let secp = Secp256k1::signing_only();
        let secret = SecretKey::from_slice(&[7u8; 32]).expect("secret");
        let pubkey = secp256k1::PublicKey::from_secret_key(&secp, &secret);
        let message = b"fluxnode-start-payload";
        let digest = signed_message_hash(message);
        let msg = Message::from_digest_slice(&digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&msg, &secret);

        // Wrong rec_id must be rejected even though (r, s) is cryptographically valid.
        let mut wrong_rec = encode_compact(&sig, true);
        let flags = wrong_rec[0].wrapping_sub(27);
        wrong_rec[0] = 27u8.wrapping_add((flags & 4) | ((flags & 3) ^ 1));
        let err = verify_signed_message(&pubkey.serialize(), &wrong_rec, message).unwrap_err();
        assert!(matches!(err, SignedMessageError::PubkeyMismatch));

        // High-S compact signature with matching flipped rec_id must be accepted (matches C++ RecoverCompact).
        let mut high_s = encode_compact(&sig, true);
        let neg_s = negate_secp256k1_scalar(&high_s[33..65]);
        high_s[33..65].copy_from_slice(&neg_s);
        let flags = high_s[0].wrapping_sub(27);
        high_s[0] = 27u8.wrapping_add((flags & 4) | ((flags & 3) ^ 1));
        verify_signed_message(&pubkey.serialize(), &high_s, message)
            .expect("high-S compact signature must verify");
    }
}
