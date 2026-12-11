//! Air-Gapped Animated QR Signing (`FXPS` v1 envelope + `FXQR` multi-part framer).
//!
//! Strictly offline signing engine and wire format for air-gapped Flux cold signers:
//! - Pure-Rust IEEE 802.3 CRC-32 for whole-payload integrity verification
//! - `AirGapEnvelope` (`FXPS` v1) wrapping unsigned/partially-signed/signed Flux transactions
//!   with explicit input prevout metadata, optional P2SH redeem scripts, and change indices
//! - `encode_fxqr_frames` & `FxqrReassembler` (`FXQR:<idx>/<total>:<crc32>:<b64url>`) with
//!   arbitrary-order reassembly, duplicate tolerance, CRC-32 & frame-count mismatch rejection,
//!   and a strict `MAX_FXQR_FRAMES` DoS bound
//! - Offline signing for standard P2PKH, 1-of-1 Post Quantum Hash Vaults (P2SH), and
//!   2-of-2 P2SH multisig (partial + final assembly), self-verified via
//!   `fluxd_script::interpreter::verify_script(..., STANDARD_SCRIPT_VERIFY_FLAGS)`
//! - Zeroization of all secret keys and PQ preimages on `Drop`
//! - Crisp UTF-8 half-block terminal QR rendering with a mandatory 4-module quiet zone

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use fluxd_consensus::money::{money_range, COIN, MAX_MONEY};
use fluxd_consensus::params::{chain_params, Network};
use fluxd_consensus::upgrades::{current_epoch, NETWORK_UPGRADE_INFO};
use fluxd_consensus::Hash256;
use fluxd_primitives::address::{script_pubkey_to_address, wif_to_secret_key};
use fluxd_primitives::hash::{hash160, sha256};
use fluxd_primitives::transaction::{
    Transaction, FLUXNODE_TX_UPGRADEABLE_VERSION, FLUXNODE_TX_VERSION,
};
use fluxd_script::interpreter::{verify_script, STANDARD_SCRIPT_VERIFY_FLAGS};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
use qrcode::{Color, EcLevel, QrCode};
use secp256k1::ecdsa::Signature;
use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::p2p::sanitize_terminal_text;
use crate::pq_vault::{
    parse_pq_multisig_redeem_script, parse_pq_vault_redeem_script, sign_pq_vault_input,
    PQ_VAULT_PREIMAGE_LEN,
};
use crate::ssp::{assemble_ssp_flux_2of2_input, parse_2of2_redeem_script};
use crate::stats::hash256_to_hex;

pub const FXPS_VERSION: u32 = 1;
pub const FXQR_PREFIX: &str = "FXQR:";
pub const DEFAULT_FXQR_CHUNK_BYTES: usize = 180;
pub const MIN_FXQR_CHUNK_BYTES: usize = 32;
pub const MAX_FXQR_CHUNK_BYTES: usize = 512;
pub const MAX_FXQR_FRAMES: usize = 64;
pub const MAX_FXQR_PAYLOAD_BYTES: usize = MAX_FXQR_FRAMES * MAX_FXQR_CHUNK_BYTES;
pub const FXQR_QUIET_ZONE: usize = 4;

/// High-fee warning thresholds (operator review guardrails).
const HIGH_FEE_ABS_ZAT: i64 = COIN / 10; // 0.1 FLUX
const HIGH_FEE_RATE_ZAT_PER_BYTE: f64 = 1_000.0;

const OP_DUP: u8 = 0x76;
const OP_HASH160: u8 = 0xa9;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_EQUAL: u8 = 0x87;
const OP_CHECKSIG: u8 = 0xac;
const OP_RETURN: u8 = 0x6a;
const OP_PUSHDATA1: u8 = 0x4c;

// ---------------------------------------------------------------------------
// Pure-Rust CRC-32 (IEEE 802.3)
// ---------------------------------------------------------------------------

/// Computes the standard IEEE 802.3 CRC-32 checksum (polynomial `0xEDB88320`).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

// ---------------------------------------------------------------------------
// Zeroizing Secret Containers
// ---------------------------------------------------------------------------

/// Secp256k1 private key + WIF compression flag, zeroized on `Drop`.
pub struct ZeroizingSecretKey {
    bytes: [u8; 32],
    compressed: bool,
}

impl ZeroizingSecretKey {
    /// Decodes a WIF private key for `network` and validates it as a secp256k1 scalar.
    pub fn from_wif(wif: &str, network: Network) -> Result<Self, String> {
        let trimmed = wif.trim();
        let (mut raw, compressed) = wif_to_secret_key(trimmed, network)
            .map_err(|err| format!("invalid WIF private key for {network:?}: {err:?}"))?;
        let valid = SecretKey::from_slice(&raw);
        if valid.is_err() {
            raw.zeroize();
            return Err("decoded WIF is not a valid secp256k1 secret key".to_string());
        }
        let key = Self {
            bytes: raw,
            compressed,
        };
        raw.zeroize();
        Ok(key)
    }

    /// Wraps raw 32-byte secret key material (validated as a secp256k1 scalar).
    pub fn from_raw_bytes(mut raw: [u8; 32], compressed: bool) -> Result<Self, String> {
        if SecretKey::from_slice(&raw).is_err() {
            raw.zeroize();
            return Err("invalid secp256k1 secret key bytes".to_string());
        }
        let key = Self {
            bytes: raw,
            compressed,
        };
        raw.zeroize();
        Ok(key)
    }

    pub fn is_compressed(&self) -> bool {
        self.compressed
    }

    fn secret_key(&self) -> Result<SecretKey, String> {
        SecretKey::from_slice(&self.bytes)
            .map_err(|_| "invalid secp256k1 secret key bytes".to_string())
    }

    /// Public key bytes honoring the WIF compression flag (33 bytes compressed, 65 uncompressed).
    pub fn pubkey_bytes(&self) -> Result<Vec<u8>, String> {
        let secp = Secp256k1::signing_only();
        let sk = self.secret_key()?;
        let pk = PublicKey::from_secret_key(&secp, &sk);
        if self.compressed {
            Ok(pk.serialize().to_vec())
        } else {
            Ok(pk.serialize_uncompressed().to_vec())
        }
    }

    /// Compressed 33-byte secp256k1 public key.
    pub fn compressed_pubkey(&self) -> Result<[u8; 33], String> {
        let secp = Secp256k1::signing_only();
        let sk = self.secret_key()?;
        Ok(PublicKey::from_secret_key(&secp, &sk).serialize())
    }
}

impl Drop for ZeroizingSecretKey {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

impl fmt::Debug for ZeroizingSecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ZeroizingSecretKey([REDACTED])")
    }
}

/// 32-byte Post Quantum Hash Vault secret preimage, zeroized on `Drop`.
pub struct ZeroizingPreimage {
    bytes: [u8; PQ_VAULT_PREIMAGE_LEN],
}

impl ZeroizingPreimage {
    pub fn from_bytes(mut raw: [u8; PQ_VAULT_PREIMAGE_LEN]) -> Self {
        let preimage = Self { bytes: raw };
        raw.zeroize();
        preimage
    }

    pub fn from_hex(hex_str: &str) -> Result<Self, String> {
        let trimmed = hex_str.trim();
        let mut decoded =
            decode_hex(trimmed).map_err(|_| "invalid hex encoding for PQ preimage".to_string())?;
        if decoded.len() != PQ_VAULT_PREIMAGE_LEN {
            decoded.zeroize();
            return Err(format!(
                "PQ preimage must be exactly {PQ_VAULT_PREIMAGE_LEN} bytes (64 hex chars)"
            ));
        }
        let mut arr = [0u8; PQ_VAULT_PREIMAGE_LEN];
        arr.copy_from_slice(&decoded);
        decoded.zeroize();
        Ok(Self::from_bytes(arr))
    }

    pub fn as_bytes(&self) -> &[u8; PQ_VAULT_PREIMAGE_LEN] {
        &self.bytes
    }

    pub fn commit_hash(&self) -> Hash256 {
        sha256(&self.bytes)
    }
}

impl Drop for ZeroizingPreimage {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

impl fmt::Debug for ZeroizingPreimage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ZeroizingPreimage([REDACTED])")
    }
}

/// Secret signing material supplied offline to `sign_airgap_envelope`.
/// All secret keys and PQ preimages are zeroized automatically on drop.
#[derive(Default)]
pub struct SigningMaterial {
    pub keys: Vec<ZeroizingSecretKey>,
    pub pq_preimages: Vec<ZeroizingPreimage>,
}

impl fmt::Debug for SigningMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningMaterial")
            .field("key_count", &self.keys.len())
            .field("pq_preimage_count", &self.pq_preimages.len())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Flux Air-Gap Signing Envelope (`FXPS` v1)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PartialSig {
    pub pubkey_hex: String,
    pub sig_hex: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AirGapInputMeta {
    pub txid: String,
    pub vout: u32,
    pub value_zat: i64,
    pub script_pubkey_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redeem_script_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<PartialSig>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AirGapEnvelope {
    pub version: u32,
    pub network: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consensus_branch_id: Option<u32>,
    /// Optional target block height used to derive the exact consensus branch epoch offline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_height: Option<i32>,
    pub unsigned_tx_hex: String,
    pub inputs: Vec<AirGapInputMeta>,
    /// Full serialized previous transactions proving every input's txid, vout, value, and
    /// scriptPubKey offline so a compromised online host cannot forge prevout values.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prev_txs: Vec<String>,
    #[serde(default)]
    pub signed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub change_output_indices: Vec<usize>,
}

/// Returns the default local target height for `network` (the highest configured upgrade
/// activation height on that network rather than blindly using `i32::MAX`).
pub fn default_consensus_target_height(network: Network) -> i32 {
    let params = chain_params(network);
    params
        .consensus
        .upgrades
        .iter()
        .map(|u| u.activation_height)
        .filter(|&h| h >= 0)
        .max()
        .unwrap_or(0)
}

/// Derives `(branch_id, epoch_name, effective_height)` locally from `chain_params(network)` at
/// `target_height` (or the network's latest configured upgrade height if `None`), never trusting
/// an untrusted online host's `consensus_branch_id`.
pub fn local_consensus_epoch_at_height(
    network: Network,
    target_height: Option<i32>,
) -> (u32, &'static str, i32) {
    let params = chain_params(network);
    let effective_height = target_height
        .filter(|&h| h >= 0)
        .unwrap_or_else(|| default_consensus_target_height(network));
    let epoch = current_epoch(effective_height, &params.consensus.upgrades);
    let info = NETWORK_UPGRADE_INFO[epoch.as_usize()];
    (info.branch_id, info.name, effective_height)
}

/// Derives Flux's active consensus branch ID locally from `chain_params(network)`,
/// never trusting an online host's untrusted `envelope.consensus_branch_id`.
pub fn local_consensus_branch_id(network: Network) -> u32 {
    local_consensus_epoch_at_height(network, None).0
}

fn decode_prev_txs_map(prev_txs: &[String]) -> Result<HashMap<Hash256, Transaction>, String> {
    let mut map: HashMap<Hash256, Transaction> = HashMap::with_capacity(prev_txs.len());
    for (idx, hex_str) in prev_txs.iter().enumerate() {
        let raw = decode_hex(hex_str.trim())
            .map_err(|_| format!("prev_txs[{idx}] contains invalid hex"))?;
        let tx = Transaction::consensus_decode(&raw)
            .map_err(|err| format!("prev_txs[{idx}] failed to decode transaction: {err:?}"))?;
        let txid = tx
            .txid()
            .map_err(|err| format!("prev_txs[{idx}] failed to hash txid: {err:?}"))?;
        if let Some(existing) = map.get(&txid) {
            if existing.consensus_encode().ok() != Some(raw) {
                return Err(format!(
                    "conflicting duplicate previous transaction in prev_txs for {}",
                    hash256_to_hex(&txid)
                ));
            }
        } else {
            map.insert(txid, tx);
        }
    }
    Ok(map)
}

/// Validates that `tx` is an overwintered transparent transaction safe for offline
/// air-gapped signing (rejecting legacy non-overwintered transactions that omit input
/// values from sighash and any transaction containing shielded components).
fn validate_supported_airgap_tx(tx: &Transaction) -> Result<(), String> {
    if !tx.f_overwintered {
        return Err(
            "air-gap cold signer rejects legacy non-overwintered transactions (must be Overwinter/Sapling v4+ so input values are committed in sighash)"
                .to_string(),
        );
    }
    if !tx.shielded_spends.is_empty()
        || !tx.shielded_outputs.is_empty()
        || !tx.join_splits.is_empty()
        || tx.value_balance != 0
    {
        return Err(
            "air-gap cold signer rejects transactions containing shielded components (shielded_spends, shielded_outputs, join_splits, or non-zero value_balance)"
                .to_string(),
        );
    }
    Ok(())
}

/// Builds the canonical 25-byte P2PKH `scriptPubKey` for a public key's HASH160.
fn p2pkh_script_pubkey_from_pubkey(pubkey: &[u8]) -> Vec<u8> {
    let pkh = hash160(pubkey);
    let mut out = Vec::with_capacity(25);
    out.push(OP_DUP);
    out.push(OP_HASH160);
    out.push(0x14);
    out.extend_from_slice(&pkh);
    out.push(OP_EQUALVERIFY);
    out.push(OP_CHECKSIG);
    out
}

impl AirGapEnvelope {
    pub fn network_str(network: Network) -> &'static str {
        match network {
            Network::Mainnet => "mainnet",
            Network::Testnet => "testnet",
            Network::Regtest => "regtest",
        }
    }

    pub fn parse_network(&self) -> Result<Network, String> {
        match self.network.trim().to_ascii_lowercase().as_str() {
            "mainnet" => Ok(Network::Mainnet),
            "testnet" => Ok(Network::Testnet),
            "regtest" => Ok(Network::Regtest),
            other => Err(format!(
                "unsupported envelope network '{}' (expected mainnet|testnet|regtest)",
                sanitize_terminal_text(other)
            )),
        }
    }

    pub fn decode_tx(&self) -> Result<Transaction, String> {
        let raw = decode_hex(&self.unsigned_tx_hex)
            .map_err(|_| "invalid hex in envelope unsigned_tx_hex".to_string())?;
        Transaction::consensus_decode(&raw)
            .map_err(|err| format!("failed to decode transaction from envelope: {err:?}"))
    }

    /// Resolves the consensus branch ID locally from `network` and optional height, ignoring
    /// any untrusted `consensus_branch_id` field supplied by an online host.
    pub fn effective_branch_id(&self, network: Network) -> u32 {
        local_consensus_epoch_at_height(network, self.target_height).0
    }

    /// Resolves `(branch_id, epoch_name, effective_height)` locally for `network`, preferring
    /// an explicit local CLI `height_override` over `self.target_height`.
    pub fn effective_consensus_epoch(
        &self,
        network: Network,
        height_override: Option<i32>,
    ) -> (u32, &'static str, i32) {
        local_consensus_epoch_at_height(network, height_override.or(self.target_height))
    }

    /// Serializes the envelope into compact JSON bytes for `FXQR` framing.
    pub fn to_compact_bytes(&self) -> Result<Vec<u8>, String> {
        if self.version != FXPS_VERSION {
            return Err(format!(
                "unsupported FXPS version {} (expected {FXPS_VERSION})",
                self.version
            ));
        }
        let _ = self.parse_network()?;
        let bytes = serde_json::to_vec(self)
            .map_err(|err| format!("failed to serialize AirGapEnvelope: {err}"))?;
        if bytes.len() > MAX_FXQR_PAYLOAD_BYTES {
            return Err(format!(
                "envelope payload ({} bytes) exceeds maximum FXQR limit ({MAX_FXQR_PAYLOAD_BYTES} bytes)",
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    /// Deserializes and structurally validates an `AirGapEnvelope` from compact JSON bytes.
    pub fn from_compact_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.is_empty() {
            return Err("empty FXQR payload".to_string());
        }
        if bytes.len() > MAX_FXQR_PAYLOAD_BYTES {
            return Err(format!(
                "FXQR payload exceeds maximum allowed size ({MAX_FXQR_PAYLOAD_BYTES} bytes)"
            ));
        }
        let env: Self = serde_json::from_slice(bytes)
            .map_err(|err| format!("failed to decode FXPS AirGapEnvelope: {err}"))?;
        if env.version != FXPS_VERSION {
            return Err(format!(
                "unsupported FXPS envelope version {} (expected {FXPS_VERSION})",
                env.version
            ));
        }
        let _ = env.parse_network()?;
        Ok(env)
    }
}

// ---------------------------------------------------------------------------
// Visual Verification Summary (`inspect_envelope`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirGapInputSummary {
    pub index: usize,
    pub txid: String,
    pub vout: u32,
    pub value_zat: i64,
    pub address: Option<String>,
    pub script_kind: String,
    pub prevout_matches_vin: bool,
    pub signatures_present: usize,
    pub signatures_required: usize,
    pub script_verified: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirGapOutputSummary {
    pub index: usize,
    pub address: Option<String>,
    pub value_zat: i64,
    pub script_kind: String,
    pub is_change: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AirGapInspection {
    pub txid: String,
    pub network: String,
    pub consensus_branch_id: u32,
    pub consensus_epoch_name: String,
    pub consensus_target_height: i32,
    pub summary_digest: String,
    pub version: i32,
    pub overwintered: bool,
    pub tx_size_bytes: usize,
    pub lock_time: u32,
    pub expiry_height: u32,
    pub signed: bool,
    pub prevouts_verified: bool,
    pub inputs: Vec<AirGapInputSummary>,
    pub external_outputs: Vec<AirGapOutputSummary>,
    pub change_outputs: Vec<AirGapOutputSummary>,
    pub total_in_zat: i64,
    pub total_out_zat: i64,
    pub external_out_zat: i64,
    pub change_out_zat: i64,
    pub fee_zat: i64,
    pub fee_rate_zat_per_byte: f64,
    pub warnings: Vec<String>,
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    buf.extend_from_slice(bytes);
}

#[allow(clippy::too_many_arguments)]
fn compute_summary_digest(
    network: &str,
    txid: &str,
    branch_id: u32,
    lock_time: u32,
    expiry_height: u32,
    inputs: &[(String, u32, i64, Vec<u8>)],
    outputs: &[(usize, Option<&str>, &[u8], i64, bool)],
    fee_zat: i64,
) -> String {
    let mut preimage = Vec::with_capacity(512);
    preimage.extend_from_slice(b"fluxd-airgap-summary-v1\0");
    push_len_prefixed(&mut preimage, network.as_bytes());
    push_len_prefixed(&mut preimage, txid.as_bytes());
    preimage.extend_from_slice(&branch_id.to_le_bytes());
    preimage.extend_from_slice(&lock_time.to_le_bytes());
    preimage.extend_from_slice(&expiry_height.to_le_bytes());
    preimage.extend_from_slice(&(inputs.len() as u64).to_le_bytes());
    for (in_txid, vout, value_zat, spk) in inputs {
        push_len_prefixed(&mut preimage, in_txid.as_bytes());
        preimage.extend_from_slice(&vout.to_le_bytes());
        preimage.extend_from_slice(&value_zat.to_le_bytes());
        push_len_prefixed(&mut preimage, spk);
    }
    preimage.extend_from_slice(&(outputs.len() as u64).to_le_bytes());
    for &(index, address, spk, value_zat, is_change) in outputs {
        preimage.extend_from_slice(&(index as u64).to_le_bytes());
        push_len_prefixed(&mut preimage, address.unwrap_or("").as_bytes());
        push_len_prefixed(&mut preimage, spk);
        preimage.extend_from_slice(&value_zat.to_le_bytes());
        preimage.push(u8::from(is_change));
    }
    preimage.extend_from_slice(&fee_zat.to_le_bytes());
    hex_bytes(&sha256(&preimage))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalInputOwnership {
    NotOwned,
    SoloOwned,
    SharedCosigner,
}

fn classify_input_local_ownership(
    spk_bytes: &[u8],
    redeem: Option<&[u8]>,
    local_p2pkh_spks: &HashSet<Vec<u8>>,
    local_compressed_pks: &HashSet<[u8; 33]>,
) -> LocalInputOwnership {
    if local_p2pkh_spks.contains(spk_bytes) {
        return LocalInputOwnership::SoloOwned;
    }
    if is_p2sh(spk_bytes) {
        if let Some(rs) = redeem {
            if hash160(rs) == spk_bytes[2..22] {
                if let Some((_, pk)) = parse_pq_vault_redeem_script(rs) {
                    return if local_compressed_pks.contains(&pk) {
                        LocalInputOwnership::SoloOwned
                    } else {
                        LocalInputOwnership::NotOwned
                    };
                }
                if let Some(pks) = parse_2of2_redeem_script(rs) {
                    let own0 = local_compressed_pks.contains(&pks[0]);
                    let own1 = local_compressed_pks.contains(&pks[1]);
                    return match (own0, own1) {
                        (true, true) => LocalInputOwnership::SoloOwned,
                        (true, false) | (false, true) => LocalInputOwnership::SharedCosigner,
                        (false, false) => LocalInputOwnership::NotOwned,
                    };
                }
                if let Some(parsed) = parse_pq_multisig_redeem_script(rs) {
                    let own0 = local_compressed_pks.contains(&parsed.pubkeys[0]);
                    let own1 = local_compressed_pks.contains(&parsed.pubkeys[1]);
                    return match (own0, own1) {
                        (true, true) => LocalInputOwnership::SoloOwned,
                        (true, false) | (false, true) => LocalInputOwnership::SharedCosigner,
                        (false, false) => LocalInputOwnership::NotOwned,
                    };
                }
            }
        }
    }
    LocalInputOwnership::NotOwned
}

/// Decodes and inspects an `AirGapEnvelope`, returning a complete visual verification summary
/// including exact totals, fee, verified external vs. change outputs, `summary_digest`, and warnings.
pub fn inspect_envelope(envelope: &AirGapEnvelope) -> Result<AirGapInspection, String> {
    inspect_envelope_with_keys(envelope, None, None)
}

/// Alias for `inspect_envelope` matching the air-gap inspection API.
pub fn inspect_airgap_envelope(envelope: &AirGapEnvelope) -> Result<AirGapInspection, String> {
    inspect_envelope_with_keys(envelope, None, None)
}

/// Decodes and inspects an `AirGapEnvelope` with optional local network verification and
/// locally supplied signing keys for cryptographic change-output ownership verification.
pub fn inspect_envelope_with_keys(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
    local_keys: Option<&[ZeroizingSecretKey]>,
) -> Result<AirGapInspection, String> {
    inspect_envelope_with_options(envelope, expected_network, local_keys, None)
}

/// Decodes and inspects an `AirGapEnvelope` with optional local network verification, local
/// signing keys, and an explicit local target height override for consensus branch selection.
pub fn inspect_envelope_with_options(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
    local_keys: Option<&[ZeroizingSecretKey]>,
    height_override: Option<i32>,
) -> Result<AirGapInspection, String> {
    if envelope.version != FXPS_VERSION {
        return Err(format!(
            "unsupported FXPS version {} (expected {FXPS_VERSION})",
            envelope.version
        ));
    }
    let network = envelope.parse_network()?;
    if let Some(expected) = expected_network {
        if network != expected {
            return Err(format!(
                "envelope network '{}' does not match expected local network '{}'",
                AirGapEnvelope::network_str(network),
                AirGapEnvelope::network_str(expected)
            ));
        }
    }
    let raw_tx = decode_hex(&envelope.unsigned_tx_hex)
        .map_err(|_| "invalid hex in unsigned_tx_hex".to_string())?;
    let tx = Transaction::consensus_decode(&raw_tx)
        .map_err(|err| format!("failed to decode transaction: {err:?}"))?;
    validate_supported_airgap_tx(&tx)?;
    let txid = tx
        .txid()
        .map(|h| hash256_to_hex(&h))
        .map_err(|err| format!("failed to compute txid: {err:?}"))?;
    let (branch_id, epoch_name, effective_height) =
        envelope.effective_consensus_epoch(network, height_override);

    let mut warnings: Vec<String> = Vec::new();
    let mut prevouts_verified = true;

    let prev_txs_map = match decode_prev_txs_map(&envelope.prev_txs) {
        Ok(map) => map,
        Err(err) => {
            prevouts_verified = false;
            warnings.push(format!(
                "UNVERIFIED PREVOUTS: embedded prev_txs failed validation ({err})"
            ));
            HashMap::new()
        }
    };

    if let Some(claimed_branch) = envelope.consensus_branch_id {
        if claimed_branch != branch_id {
            warnings.push(format!(
                "Envelope claims consensus_branch_id 0x{claimed_branch:08x}, which does not match local {} ({epoch_name} @ height {effective_height}) branch ID 0x{branch_id:08x}; ignoring envelope value",
                AirGapEnvelope::network_str(network)
            ));
        }
    }

    if tx.fluxnode.is_some()
        || tx.version == FLUXNODE_TX_VERSION
        || tx.version == FLUXNODE_TX_UPGRADEABLE_VERSION
    {
        warnings.push(
            "FluxNode special transactions are not supported by standard air-gap signing"
                .to_string(),
        );
    }
    if tx.vin.is_empty() {
        prevouts_verified = false;
        warnings.push("Transaction has zero inputs".to_string());
    }
    if tx.vin.len() != envelope.inputs.len() {
        prevouts_verified = false;
        warnings.push(format!(
            "Unverified prevout mismatch: transaction has {} input(s), envelope metadata has {}",
            tx.vin.len(),
            envelope.inputs.len()
        ));
    }

    let mut local_p2pkh_spks: HashSet<Vec<u8>> = HashSet::new();
    let mut local_compressed_pks: HashSet<[u8; 33]> = HashSet::new();
    if let Some(keys) = local_keys {
        for key in keys {
            let pk_bytes = key.pubkey_bytes()?;
            local_p2pkh_spks.insert(p2pkh_script_pubkey_from_pubkey(&pk_bytes));
            local_compressed_pks.insert(key.compressed_pubkey()?);
        }
    }

    let mut known_input_spks: HashSet<Vec<u8>> = HashSet::new();
    let mut shared_cosigner_input_spks: HashSet<Vec<u8>> = HashSet::new();
    let mut spent_p2sh_spks: HashMap<Vec<u8>, String> = HashMap::new();
    let mut all_input_spks: Vec<Option<Vec<u8>>> = Vec::with_capacity(tx.vin.len());
    let mut total_in_zat: i64 = 0;
    let mut input_summaries = Vec::with_capacity(tx.vin.len());
    let mut digest_inputs: Vec<(String, u32, i64, Vec<u8>)> = Vec::with_capacity(tx.vin.len());
    let mut verified_count = 0usize;

    for (idx, vin) in tx.vin.iter().enumerate() {
        let vin_txid_hex = hash256_to_hex(&vin.prevout.hash);
        if let Some(meta) = envelope.inputs.get(idx) {
            let meta_hash = parse_display_txid(&meta.txid);
            let mut prevout_matches_vin =
                meta_hash.is_ok_and(|h| h == vin.prevout.hash) && meta.vout == vin.prevout.index;
            if !prevout_matches_vin {
                prevouts_verified = false;
                warnings.push(format!(
                    "Unverified prevout mismatch on input #{idx}: tx references {vin_txid_hex}:{}, metadata claims {}:{}",
                    vin.prevout.index,
                    sanitize_terminal_text(&meta.txid),
                    meta.vout
                ));
            }
            if !money_range(meta.value_zat) {
                prevouts_verified = false;
                warnings.push(format!(
                    "Input #{idx} has out-of-range value {} zat",
                    meta.value_zat
                ));
            } else {
                match total_in_zat.checked_add(meta.value_zat) {
                    Some(sum) if sum <= MAX_MONEY => total_in_zat = sum,
                    _ => {
                        prevouts_verified = false;
                        warnings.push("Total input amount overflows MAX_MONEY".to_string());
                    }
                }
            }

            let spk = decode_hex(&meta.script_pubkey_hex).ok();
            match prev_txs_map.get(&vin.prevout.hash) {
                Some(prev_tx) => match prev_tx.vout.get(vin.prevout.index as usize) {
                    Some(prev_out) => {
                        if prev_out.value != meta.value_zat {
                            prevouts_verified = false;
                            prevout_matches_vin = false;
                            warnings.push(format!(
                                "UNVERIFIED PREVOUT VALUE MISMATCH on input #{idx}: embedded previous transaction commits {} zat, envelope metadata claims {} zat",
                                prev_out.value, meta.value_zat
                            ));
                        }
                        if spk.as_deref() != Some(prev_out.script_pubkey.as_slice()) {
                            prevouts_verified = false;
                            prevout_matches_vin = false;
                            warnings.push(format!(
                                "UNVERIFIED PREVOUT SCRIPT MISMATCH on input #{idx}: embedded previous transaction scriptPubKey does not match envelope metadata"
                            ));
                        }
                    }
                    None => {
                        prevouts_verified = false;
                        prevout_matches_vin = false;
                        warnings.push(format!(
                            "UNVERIFIED PREVOUT on input #{idx}: output index {} out of range in previous transaction {vin_txid_hex}",
                            vin.prevout.index
                        ));
                    }
                },
                None => {
                    prevouts_verified = false;
                    warnings.push(format!(
                        "UNVERIFIED PREVOUT on input #{idx}: full previous transaction ({vin_txid_hex}) is missing from envelope; input value cannot be cryptographically verified offline and signing will be refused"
                    ));
                }
            }
            let redeem = meta
                .redeem_script_hex
                .as_deref()
                .and_then(|h| decode_hex(h).ok());
            let mut p2sh_redeem_ok = true;

            let (address, script_kind, sigs_req) = match spk.as_deref() {
                Some(spk_bytes) => {
                    if is_p2sh(spk_bytes) {
                        match redeem.as_deref() {
                            Some(rs) => {
                                let expected = &spk_bytes[2..22];
                                if hash160(rs) != *expected {
                                    prevouts_verified = false;
                                    p2sh_redeem_ok = false;
                                    warnings.push(format!(
                                        "Input #{idx} redeemScript HASH160 does not match P2SH scriptPubKey"
                                    ));
                                }
                            }
                            None => {
                                p2sh_redeem_ok = false;
                                warnings.push(format!(
                                    "Input #{idx} is P2SH but missing redeem_script_hex"
                                ));
                            }
                        }
                    }
                    let kind = classify_airgap_script(spk_bytes, redeem.as_deref());
                    if kind == "unknown" {
                        warnings.push(format!("Input #{idx} has unknown/non-standard script"));
                    }
                    let req = required_signatures_for_kind(kind);
                    (
                        script_pubkey_to_address(spk_bytes, network),
                        kind.to_string(),
                        req,
                    )
                }
                None => {
                    prevouts_verified = false;
                    warnings.push(format!("Input #{idx} has invalid script_pubkey_hex"));
                    (None, "unknown".to_string(), 1)
                }
            };

            let script_verified = spk.as_deref().is_some_and(|spk_bytes| {
                !vin.script_sig.is_empty()
                    && verify_script(
                        &vin.script_sig,
                        spk_bytes,
                        &tx,
                        idx,
                        meta.value_zat,
                        STANDARD_SCRIPT_VERIFY_FLAGS,
                        branch_id,
                    )
                    .is_ok()
            });
            if script_verified {
                verified_count += 1;
            }

            all_input_spks.push(if prevout_matches_vin && p2sh_redeem_ok {
                spk.clone()
            } else {
                None
            });
            if prevout_matches_vin && p2sh_redeem_ok {
                if let Some(spk_bytes) = spk.as_deref() {
                    if is_p2sh(spk_bytes) {
                        spent_p2sh_spks.insert(spk_bytes.to_vec(), script_kind.clone());
                    }
                    match local_keys {
                        // Security invariant (H1): When local signing keys are supplied, prove
                        // ownership strictly from those keys. Never trust a pre-signed foreign
                        // input (`script_verified`) as evidence that an output back to that
                        // script belongs to the operator's wallet, and do not silently trust a
                        // mixed shared 2-of-2 script or spent single-use P2SH/PQ vault script.
                        Some(_) => match classify_input_local_ownership(
                            spk_bytes,
                            redeem.as_deref(),
                            &local_p2pkh_spks,
                            &local_compressed_pks,
                        ) {
                            LocalInputOwnership::SoloOwned => {
                                if !is_p2sh(spk_bytes) {
                                    known_input_spks.insert(spk_bytes.to_vec());
                                }
                            }
                            LocalInputOwnership::SharedCosigner => {
                                shared_cosigner_input_spks.insert(spk_bytes.to_vec());
                            }
                            LocalInputOwnership::NotOwned => {
                                warnings.push(format!(
                                    "Input #{idx} is NOT owned by the provided local signing keys (foreign/external input); verify all outputs carefully"
                                ));
                            }
                        },
                        None => {
                            if !is_p2sh(spk_bytes) {
                                known_input_spks.insert(spk_bytes.to_vec());
                            }
                        }
                    }
                }
            }

            let sigs_present = if script_verified {
                sigs_req
            } else {
                meta.signatures.len()
            };

            digest_inputs.push((
                vin_txid_hex.clone(),
                vin.prevout.index,
                meta.value_zat,
                spk.unwrap_or_default(),
            ));

            input_summaries.push(AirGapInputSummary {
                index: idx,
                txid: vin_txid_hex,
                vout: vin.prevout.index,
                value_zat: meta.value_zat,
                address,
                script_kind,
                prevout_matches_vin,
                signatures_present: sigs_present,
                signatures_required: sigs_req,
                script_verified,
            });
        } else {
            prevouts_verified = false;
            all_input_spks.push(None);
            digest_inputs.push((vin_txid_hex.clone(), vin.prevout.index, 0, Vec::new()));
            input_summaries.push(AirGapInputSummary {
                index: idx,
                txid: vin_txid_hex,
                vout: vin.prevout.index,
                value_zat: 0,
                address: None,
                script_kind: "missing_metadata".to_string(),
                prevout_matches_vin: false,
                signatures_present: 0,
                signatures_required: 1,
                script_verified: false,
            });
        }
    }

    let mut change_set = HashSet::new();
    for &idx in &envelope.change_output_indices {
        if idx >= tx.vout.len() {
            warnings.push(format!(
                "change_output_indices contains out-of-range output index #{idx}"
            ));
        } else {
            change_set.insert(idx);
        }
    }

    let mut external_outputs = Vec::new();
    let mut change_outputs = Vec::new();
    let mut digest_output_meta: Vec<(usize, Option<String>, i64, bool)> =
        Vec::with_capacity(tx.vout.len());
    let mut total_out_zat: i64 = 0;
    let mut external_out_zat: i64 = 0;
    let mut change_out_zat: i64 = 0;

    for (idx, vout) in tx.vout.iter().enumerate() {
        if !money_range(vout.value) {
            warnings.push(format!(
                "Output #{idx} has out-of-range value {} zat",
                vout.value
            ));
        } else if let Some(sum) = total_out_zat.checked_add(vout.value) {
            total_out_zat = sum;
        } else {
            warnings.push("Total output amount overflows i64".to_string());
        }

        let kind = classify_airgap_script(&vout.script_pubkey, None);
        if kind == "unknown" {
            warnings.push(format!("Output #{idx} uses unknown/non-standard script"));
        }
        let address = script_pubkey_to_address(&vout.script_pubkey, network);
        let claimed_change = change_set.contains(&idx);
        let spent_p2sh_kind = spent_p2sh_spks.get(&vout.script_pubkey).map(String::as_str);
        if let Some(p2sh_kind) = spent_p2sh_kind {
            if p2sh_kind.starts_with("pq_vault") {
                warnings.push(format!(
                    "Single-use vault reuse warning on output #{idx}: output sends funds back to a Post Quantum vault P2SH script ({p2sh_kind}) being spent in this transaction (revealing its preimage and public key on-chain); send change to a fresh address instead"
                ));
            } else {
                warnings.push(format!(
                    "Single-use P2SH reuse warning on output #{idx}: output sends funds back to a P2SH script ({p2sh_kind}) being spent in this transaction; verify script ownership and single-use hygiene before signing"
                ));
            }
        }
        let shared_uniform_change = shared_cosigner_input_spks.contains(&vout.script_pubkey)
            && !all_input_spks.is_empty()
            && all_input_spks
                .iter()
                .all(|inp| inp.as_deref() == Some(vout.script_pubkey.as_slice()));
        let locally_proven_change = spent_p2sh_kind.is_none()
            && (known_input_spks.contains(&vout.script_pubkey)
                || local_p2pkh_spks.contains(&vout.script_pubkey)
                || shared_uniform_change);
        let is_change = claimed_change && locally_proven_change;
        if claimed_change && spent_p2sh_kind.is_some() {
            warnings.push(format!(
                "Output #{idx} returns funds to a spent P2SH/vault script and is NOT marked as safe verified change; review as an external output"
            ));
        } else if claimed_change && shared_uniform_change {
            warnings.push(format!(
                "Change output #{idx} returns to a shared 2-of-2 P2SH script; verify both co-signer keys before signing"
            ));
        } else if claimed_change && !locally_proven_change {
            warnings.push(format!(
                "Unverified change claim on output #{idx}: envelope listed index #{idx} in change_output_indices without local ownership proof; treating as external recipient"
            ));
        }

        digest_output_meta.push((idx, address.clone(), vout.value, is_change));
        let summary = AirGapOutputSummary {
            index: idx,
            address,
            value_zat: vout.value,
            script_kind: kind.to_string(),
            is_change,
        };
        if is_change {
            change_out_zat = change_out_zat.saturating_add(vout.value);
            change_outputs.push(summary);
        } else {
            external_out_zat = external_out_zat.saturating_add(vout.value);
            external_outputs.push(summary);
        }
    }

    let fee_zat = total_in_zat.saturating_sub(total_out_zat);
    let tx_size_bytes = raw_tx.len();
    let fee_rate_zat_per_byte = if tx_size_bytes > 0 && fee_zat >= 0 {
        fee_zat as f64 / tx_size_bytes as f64
    } else {
        0.0
    };

    if fee_zat < 0 {
        warnings.push(format!(
            "Invalid negative fee ({} zat): outputs exceed inputs",
            fee_zat
        ));
    } else if prevouts_verified {
        let high_ratio = total_in_zat > 0 && fee_zat > total_in_zat / 10;
        if fee_zat > HIGH_FEE_ABS_ZAT
            || high_ratio
            || fee_rate_zat_per_byte > HIGH_FEE_RATE_ZAT_PER_BYTE
        {
            warnings.push(format!(
                "High network fee detected: {} FLUX ({fee_zat} zat, {:.2} zat/B)",
                format_flux(fee_zat),
                fee_rate_zat_per_byte
            ));
        }
    }

    let signed = !tx.vin.is_empty() && verified_count == tx.vin.len() && prevouts_verified;
    let network_str = AirGapEnvelope::network_str(network);
    let digest_outputs: Vec<(usize, Option<&str>, &[u8], i64, bool)> = digest_output_meta
        .iter()
        .enumerate()
        .map(|(i, (idx, addr, val, is_change))| {
            (
                *idx,
                addr.as_deref(),
                tx.vout[i].script_pubkey.as_slice(),
                *val,
                *is_change,
            )
        })
        .collect();
    let summary_digest = compute_summary_digest(
        network_str,
        &txid,
        branch_id,
        tx.lock_time,
        tx.expiry_height,
        &digest_inputs,
        &digest_outputs,
        fee_zat,
    );

    Ok(AirGapInspection {
        txid,
        network: network_str.to_string(),
        consensus_branch_id: branch_id,
        consensus_epoch_name: epoch_name.to_string(),
        consensus_target_height: effective_height,
        summary_digest,
        version: tx.version,
        overwintered: tx.f_overwintered,
        tx_size_bytes,
        lock_time: tx.lock_time,
        expiry_height: tx.expiry_height,
        signed,
        prevouts_verified,
        inputs: input_summaries,
        external_outputs,
        change_outputs,
        total_in_zat,
        total_out_zat,
        external_out_zat,
        change_out_zat,
        fee_zat,
        fee_rate_zat_per_byte,
        warnings,
    })
}

/// Renders a human-readable visual verification summary for an air-gapped operator.
pub fn format_inspection_summary(summary: &AirGapInspection) -> String {
    let mut lines = Vec::new();
    lines.push("Flux Air-Gap Transaction Summary (FXPS v1)".to_string());
    lines.push(format!(
        "  Network:      {}",
        sanitize_terminal_text(&summary.network)
    ));
    lines.push(format!(
        "  Consensus:    {} (branch_id 0x{:08x} @ height {})",
        sanitize_terminal_text(&summary.consensus_epoch_name),
        summary.consensus_branch_id,
        summary.consensus_target_height
    ));
    lines.push(format!(
        "  TxID:         {}",
        sanitize_terminal_text(&summary.txid)
    ));
    lines.push(format!(
        "  SummaryHash:  {}",
        sanitize_terminal_text(&summary.summary_digest)
    ));
    lines.push(format!(
        "  Version:      {}{}",
        summary.version,
        if summary.overwintered {
            " (overwintered/sapling)"
        } else {
            " (legacy)"
        }
    ));
    lines.push(format!("  Size:         {} bytes", summary.tx_size_bytes));
    if summary.lock_time != 0 {
        lines.push(format!("  LockTime:     {}", summary.lock_time));
    }
    if summary.expiry_height != 0 {
        lines.push(format!("  ExpiryHeight: {}", summary.expiry_height));
    }
    lines.push(format!(
        "  Prevouts:     {}",
        if summary.prevouts_verified {
            "VERIFIED"
        } else {
            "UNVERIFIED / MISMATCH"
        }
    ));
    let verified_inputs = summary.inputs.iter().filter(|i| i.script_verified).count();
    lines.push(format!(
        "  Status:       {} ({verified_inputs}/{} inputs verified)",
        if summary.signed {
            "SIGNED & VERIFIED"
        } else if summary.inputs.iter().any(|i| i.signatures_present > 0) {
            "PARTIALLY SIGNED"
        } else {
            "UNSIGNED"
        },
        summary.inputs.len()
    ));

    lines.push(String::new());
    lines.push(format!("Inputs ({}):", summary.inputs.len()));
    for inp in &summary.inputs {
        let addr = inp
            .address
            .as_deref()
            .map(sanitize_terminal_text)
            .unwrap_or_else(|| "<non-standard>".to_string());
        let match_tag = if inp.prevout_matches_vin {
            "ok"
        } else {
            "MISMATCH"
        };
        let sig_tag = if inp.script_verified {
            "verified".to_string()
        } else {
            format!(
                "sigs {}/{}",
                inp.signatures_present, inp.signatures_required
            )
        };
        lines.push(format!(
            "  [{}] {}:{}  {} FLUX  {}  [{} | prevout:{} | {}]",
            inp.index,
            sanitize_terminal_text(&inp.txid),
            inp.vout,
            format_flux(inp.value_zat),
            addr,
            sanitize_terminal_text(&inp.script_kind),
            match_tag,
            sig_tag
        ));
    }

    lines.push(String::new());
    lines.push(format!(
        "Destinations / External Outputs ({}):",
        summary.external_outputs.len()
    ));
    if summary.external_outputs.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for out in &summary.external_outputs {
            let addr = out
                .address
                .as_deref()
                .map(sanitize_terminal_text)
                .unwrap_or_else(|| "<non-standard>".to_string());
            lines.push(format!(
                "  [{}] {}  {} FLUX  [{}]",
                out.index,
                addr,
                format_flux(out.value_zat),
                sanitize_terminal_text(&out.script_kind)
            ));
        }
    }

    lines.push(String::new());
    lines.push(format!(
        "Change Outputs ({}):",
        summary.change_outputs.len()
    ));
    if summary.change_outputs.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        for out in &summary.change_outputs {
            let addr = out
                .address
                .as_deref()
                .map(sanitize_terminal_text)
                .unwrap_or_else(|| "<non-standard>".to_string());
            lines.push(format!(
                "  [{}] {}  {} FLUX  [{} | CHANGE]",
                out.index,
                addr,
                format_flux(out.value_zat),
                sanitize_terminal_text(&out.script_kind)
            ));
        }
    }

    lines.push(String::new());
    lines.push("Totals:".to_string());
    lines.push(format!(
        "  Total In:     {} FLUX ({} zat)",
        format_flux(summary.total_in_zat),
        summary.total_in_zat
    ));
    lines.push(format!(
        "  External Out: {} FLUX ({} zat)",
        format_flux(summary.external_out_zat),
        summary.external_out_zat
    ));
    lines.push(format!(
        "  Change Out:   {} FLUX ({} zat)",
        format_flux(summary.change_out_zat),
        summary.change_out_zat
    ));
    lines.push(format!(
        "  Total Out:    {} FLUX ({} zat)",
        format_flux(summary.total_out_zat),
        summary.total_out_zat
    ));
    lines.push(format!(
        "  Network Fee:  {} FLUX ({} zat, {:.2} zat/B)",
        format_flux(summary.fee_zat),
        summary.fee_zat,
        summary.fee_rate_zat_per_byte
    ));

    if !summary.warnings.is_empty() {
        lines.push(String::new());
        lines.push("WARNINGS:".to_string());
        for w in &summary.warnings {
            lines.push(format!("  ! {}", sanitize_terminal_text(w)));
        }
    }

    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Multi-Part Animated QR Framer (`FXQR`)
// ---------------------------------------------------------------------------

/// Splits raw payload bytes into `FXQR:<1-based-index>/<total>:<crc32_hex>:<b64url>` frames.
pub fn encode_fxqr_payload_frames(
    payload: &[u8],
    max_chunk_bytes: usize,
) -> Result<Vec<String>, String> {
    if payload.is_empty() {
        return Err("cannot frame an empty FXQR payload".to_string());
    }
    if !(MIN_FXQR_CHUNK_BYTES..=MAX_FXQR_CHUNK_BYTES).contains(&max_chunk_bytes) {
        return Err(format!(
            "max_chunk_bytes must be between {MIN_FXQR_CHUNK_BYTES} and {MAX_FXQR_CHUNK_BYTES}"
        ));
    }
    if payload.len() > MAX_FXQR_PAYLOAD_BYTES {
        return Err(format!(
            "FXQR payload ({} bytes) exceeds maximum limit ({MAX_FXQR_PAYLOAD_BYTES} bytes)",
            payload.len()
        ));
    }
    let total = payload.len().div_ceil(max_chunk_bytes);
    if total > MAX_FXQR_FRAMES {
        return Err(format!(
            "FXQR payload requires {total} frames, exceeding MAX_FXQR_FRAMES ({MAX_FXQR_FRAMES})"
        ));
    }
    let crc = crc32_ieee(payload);
    let crc_hex = format!("{crc:08X}");
    let mut frames = Vec::with_capacity(total);
    for (idx, chunk) in payload.chunks(max_chunk_bytes).enumerate() {
        let encoded = URL_SAFE_NO_PAD.encode(chunk);
        frames.push(format!(
            "{FXQR_PREFIX}{}/{total}:{crc_hex}:{encoded}",
            idx + 1
        ));
    }
    Ok(frames)
}

/// Encodes an `AirGapEnvelope` into multi-part `FXQR` frames.
pub fn encode_fxqr_frames(
    envelope: &AirGapEnvelope,
    max_chunk_bytes: usize,
) -> Result<Vec<String>, String> {
    let bytes = envelope.to_compact_bytes()?;
    encode_fxqr_payload_frames(&bytes, max_chunk_bytes)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FxqrProgress {
    pub received_count: usize,
    pub total_count: usize,
    pub missing_indices: Vec<usize>,
    pub complete: bool,
}

/// Order-independent, duplicate-tolerant, DoS-bounded `FXQR` multi-frame reassembler.
#[derive(Clone, Debug, Default)]
pub struct FxqrReassembler {
    expected_total: Option<usize>,
    expected_crc32: Option<u32>,
    chunks: BTreeMap<usize, Vec<u8>>,
}

impl FxqrReassembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn expected_crc32_hex(&self) -> Option<String> {
        self.expected_crc32.map(|crc| format!("{crc:08X}"))
    }

    pub fn progress(&self) -> FxqrProgress {
        let total = self.expected_total.unwrap_or(0);
        let missing_indices = if total == 0 {
            Vec::new()
        } else {
            (1..=total)
                .filter(|idx| !self.chunks.contains_key(idx))
                .collect()
        };
        let received_count = self.chunks.len();
        let complete = total > 0 && received_count == total;
        FxqrProgress {
            received_count,
            total_count: total,
            missing_indices,
            complete,
        }
    }

    pub fn is_complete(&self) -> bool {
        self.expected_total
            .is_some_and(|total| total > 0 && self.chunks.len() == total)
    }

    /// Feeds one `FXQR:<index>/<total>:<crc32_hex>:<b64url>` frame into the reassembler.
    pub fn feed_frame(&mut self, raw_frame: &str) -> Result<FxqrProgress, String> {
        let trimmed = raw_frame.trim();
        let rest = trimmed
            .strip_prefix(FXQR_PREFIX)
            .ok_or_else(|| "frame missing 'FXQR:' prefix".to_string())?;
        let mut parts = rest.split(':');
        let index_total = parts
            .next()
            .ok_or_else(|| "frame missing index/total field".to_string())?;
        let crc_str = parts
            .next()
            .ok_or_else(|| "frame missing CRC-32 field".to_string())?;
        let chunk_b64 = parts
            .next()
            .ok_or_else(|| "frame missing base64url payload chunk".to_string())?;
        if parts.next().is_some() {
            return Err("frame contains unexpected extra ':' delimiter".to_string());
        }

        let (idx_str, total_str) = index_total
            .split_once('/')
            .ok_or_else(|| "frame index/total must be '<index>/<total>'".to_string())?;
        let index: usize = idx_str
            .parse()
            .map_err(|_| format!("invalid frame index '{}'", sanitize_terminal_text(idx_str)))?;
        let total: usize = total_str.parse().map_err(|_| {
            format!(
                "invalid frame total '{}'",
                sanitize_terminal_text(total_str)
            )
        })?;

        if total == 0 || total > MAX_FXQR_FRAMES {
            return Err(format!(
                "frame total {total} out of allowed range (1..={MAX_FXQR_FRAMES})"
            ));
        }
        if index == 0 || index > total {
            return Err(format!(
                "frame index {index} out of range for total {total}"
            ));
        }

        if crc_str.len() != 8 || !crc_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("frame CRC-32 must be 8 hex characters".to_string());
        }
        let crc =
            u32::from_str_radix(crc_str, 16).map_err(|_| "invalid frame CRC-32 hex".to_string())?;

        if chunk_b64.is_empty() {
            return Err("frame chunk payload is empty".to_string());
        }
        // Bound base64 string length before decoding to avoid oversized allocations.
        let max_b64_len = (MAX_FXQR_CHUNK_BYTES * 4).div_ceil(3);
        if chunk_b64.len() > max_b64_len {
            return Err("frame chunk exceeds maximum allowed chunk size".to_string());
        }
        let decoded = URL_SAFE_NO_PAD
            .decode(chunk_b64)
            .map_err(|_| "frame chunk is not valid base64url".to_string())?;
        if decoded.is_empty() || decoded.len() > MAX_FXQR_CHUNK_BYTES {
            return Err(format!(
                "decoded frame chunk size ({} bytes) out of range (1..={MAX_FXQR_CHUNK_BYTES})",
                decoded.len()
            ));
        }

        if let Some(prev_total) = self.expected_total {
            if prev_total != total {
                return Err(format!(
                    "frame total mismatch: expected {prev_total}, got {total}"
                ));
            }
        }
        if let Some(prev_crc) = self.expected_crc32 {
            if prev_crc != crc {
                return Err(format!(
                    "frame CRC-32 mismatch: expected {prev_crc:08X}, got {crc:08X}"
                ));
            }
        }

        if let Some(existing) = self.chunks.get(&index) {
            if existing != &decoded {
                return Err(format!(
                    "conflicting payload for duplicate frame index {index}/{total}"
                ));
            }
            return Ok(self.progress());
        }

        self.expected_total = Some(total);
        self.expected_crc32 = Some(crc);
        self.chunks.insert(index, decoded);
        Ok(self.progress())
    }

    /// Reassembles all received chunks in order and verifies the whole-payload CRC-32.
    pub fn assemble_bytes(&self) -> Result<Vec<u8>, String> {
        let total = self
            .expected_total
            .ok_or_else(|| "no FXQR frames received".to_string())?;
        let expected_crc = self
            .expected_crc32
            .ok_or_else(|| "no FXQR frames received".to_string())?;
        if self.chunks.len() != total {
            let missing: Vec<String> = (1..=total)
                .filter(|idx| !self.chunks.contains_key(idx))
                .map(|idx| idx.to_string())
                .collect();
            return Err(format!(
                "incomplete FXQR payload: received {}/{total}, missing frame(s): {}",
                self.chunks.len(),
                missing.join(", ")
            ));
        }

        let mut payload = Vec::new();
        for idx in 1..=total {
            let chunk = self
                .chunks
                .get(&idx)
                .ok_or_else(|| format!("missing FXQR frame {idx}/{total}"))?;
            if payload.len().saturating_add(chunk.len()) > MAX_FXQR_PAYLOAD_BYTES {
                return Err(format!(
                    "assembled FXQR payload exceeds maximum limit ({MAX_FXQR_PAYLOAD_BYTES} bytes)"
                ));
            }
            payload.extend_from_slice(chunk);
        }

        let actual_crc = crc32_ieee(&payload);
        if actual_crc != expected_crc {
            return Err(format!(
                "FXQR whole-payload CRC-32 verification failed: expected {expected_crc:08X}, computed {actual_crc:08X}"
            ));
        }
        Ok(payload)
    }

    /// Reassembles and decodes the `AirGapEnvelope` after whole-payload CRC-32 verification.
    pub fn assemble_envelope(&self) -> Result<AirGapEnvelope, String> {
        let bytes = self.assemble_bytes()?;
        AirGapEnvelope::from_compact_bytes(&bytes)
    }
}

/// Extracts `FXQR:...` frame tokens from freeform text, whitespace-separated tokens,
/// or a JSON array of strings.
pub fn extract_fxqr_frames_from_text(input: &str) -> Result<Vec<String>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("no FXQR frames provided".to_string());
    }
    if trimmed.starts_with('[') {
        let parsed: Vec<String> = serde_json::from_str(trimmed)
            .map_err(|err| format!("failed to parse JSON FXQR frames array: {err}"))?;
        let frames: Vec<String> = parsed
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if frames.is_empty() {
            return Err("JSON FXQR frames array is empty".to_string());
        }
        return Ok(frames);
    }

    let mut frames = Vec::new();
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        for token in line.split_whitespace() {
            if token.starts_with(FXQR_PREFIX) {
                frames.push(token.to_string());
            } else {
                return Err(format!(
                    "unexpected non-FXQR token '{}'",
                    sanitize_terminal_text(token)
                ));
            }
        }
    }
    if frames.is_empty() {
        return Err("no FXQR frames found in input".to_string());
    }
    Ok(frames)
}

/// Convenience helper: feeds a slice of `FXQR` frames into a fresh `FxqrReassembler`
/// and returns the verified `AirGapEnvelope`.
pub fn reassemble_fxqr_envelope<S: AsRef<str>>(frames: &[S]) -> Result<AirGapEnvelope, String> {
    let mut reassembler = FxqrReassembler::new();
    for frame in frames {
        reassembler.feed_frame(frame.as_ref())?;
    }
    reassembler.assemble_envelope()
}

// ---------------------------------------------------------------------------
// Offline Air-Gap Signing Engine
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AirGapSignOutcome {
    pub txid: String,
    pub signed_inputs_now: usize,
    pub verified_inputs: usize,
    pub total_inputs: usize,
    pub complete: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AirGapVerificationStatus {
    pub txid: String,
    pub hex: String,
    pub complete: bool,
    pub signed_inputs: usize,
    pub total_inputs: usize,
    pub errors: Vec<String>,
}

/// Validates envelope structure, network binding, supported transaction type, and
/// prevout alignment strictly before signing or finalizing.
pub fn validate_airgap_envelope(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
) -> Result<(Network, Transaction, u32), String> {
    validate_airgap_envelope_with_options(envelope, expected_network, None, true)
}

fn validate_airgap_envelope_with_options(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
    height_override: Option<i32>,
    require_prev_txs: bool,
) -> Result<(Network, Transaction, u32), String> {
    if envelope.version != FXPS_VERSION {
        return Err(format!(
            "unsupported FXPS version {} (expected {FXPS_VERSION})",
            envelope.version
        ));
    }
    let network = envelope.parse_network()?;
    if let Some(expected) = expected_network {
        if network != expected {
            return Err(format!(
                "envelope network '{}' does not match expected local network '{}'",
                AirGapEnvelope::network_str(network),
                AirGapEnvelope::network_str(expected)
            ));
        }
    }
    let tx = envelope.decode_tx()?;
    if tx.fluxnode.is_some()
        || tx.version == FLUXNODE_TX_VERSION
        || tx.version == FLUXNODE_TX_UPGRADEABLE_VERSION
    {
        return Err(
            "air-gap cold signer does not support FluxNode special transactions".to_string(),
        );
    }
    validate_supported_airgap_tx(&tx)?;
    if tx.vin.is_empty() {
        return Err("transaction has no inputs".to_string());
    }
    if tx.vin.len() != envelope.inputs.len() {
        return Err(format!(
            "prevout metadata count ({}) does not match transaction input count ({})",
            envelope.inputs.len(),
            tx.vin.len()
        ));
    }

    let prev_txs_map = decode_prev_txs_map(&envelope.prev_txs)?;

    let mut total_in: i64 = 0;
    for (idx, (vin, meta)) in tx.vin.iter().zip(envelope.inputs.iter()).enumerate() {
        let meta_hash = parse_display_txid(&meta.txid)
            .map_err(|err| format!("input #{idx} invalid metadata txid: {err}"))?;
        if meta_hash != vin.prevout.hash || meta.vout != vin.prevout.index {
            return Err(format!(
                "prevout mismatch on input #{idx}: tx references {}:{}, envelope claims {}:{}",
                hash256_to_hex(&vin.prevout.hash),
                vin.prevout.index,
                sanitize_terminal_text(&meta.txid),
                meta.vout
            ));
        }
        if !money_range(meta.value_zat) {
            return Err(format!(
                "input #{idx} has out-of-range value {} zat",
                meta.value_zat
            ));
        }
        let spk = decode_hex(&meta.script_pubkey_hex)
            .map_err(|_| format!("input #{idx} has invalid script_pubkey_hex"))?;
        match prev_txs_map.get(&vin.prevout.hash) {
            Some(prev_tx) => {
                let prev_out = prev_tx
                    .vout
                    .get(vin.prevout.index as usize)
                    .ok_or_else(|| {
                        format!(
                            "input #{idx} vout {} out of range in previous transaction {}",
                            vin.prevout.index,
                            hash256_to_hex(&vin.prevout.hash)
                        )
                    })?;
                if prev_out.value != meta.value_zat {
                    return Err(format!(
                        "refusing to trust forged prevout value on input #{idx}: previous transaction commits {} zat, envelope claims {} zat",
                        prev_out.value, meta.value_zat
                    ));
                }
                if prev_out.script_pubkey != spk {
                    return Err(format!(
                        "refusing to trust mismatched scriptPubKey on input #{idx}: previous transaction scriptPubKey differs from envelope metadata"
                    ));
                }
            }
            None if require_prev_txs => {
                return Err(format!(
                    "refusing to sign with unverified prevout value on input #{idx}: full previous transaction ({}) is missing from envelope prev_txs",
                    hash256_to_hex(&vin.prevout.hash)
                ));
            }
            None => {}
        }
        total_in = total_in
            .checked_add(meta.value_zat)
            .filter(|&sum| sum <= MAX_MONEY)
            .ok_or_else(|| "total input amount exceeds MAX_MONEY".to_string())?;
    }

    let mut total_out: i64 = 0;
    for (idx, out) in tx.vout.iter().enumerate() {
        if !money_range(out.value) {
            return Err(format!(
                "output #{idx} has out-of-range value {} zat",
                out.value
            ));
        }
        total_out = total_out
            .checked_add(out.value)
            .filter(|&sum| sum <= MAX_MONEY)
            .ok_or_else(|| "total output amount exceeds MAX_MONEY".to_string())?;
    }
    if total_in < total_out {
        return Err(format!(
            "total inputs ({total_in} zat) are less than total outputs ({total_out} zat)"
        ));
    }

    let (branch_id, _, _) = envelope.effective_consensus_epoch(network, height_override);
    Ok((network, tx, branch_id))
}

/// Signs all matching inputs of `envelope` strictly offline using `material`.
///
/// Supported input types:
/// 1. Standard P2PKH (verified via `verify_script(..., STANDARD_SCRIPT_VERIFY_FLAGS)`)
/// 2. Post Quantum Hash Vault 1-of-1 P2SH (requires matching WIF key + 32-byte preimage)
/// 3. 2-of-2 P2SH Multisig (attaches verified partial signature, and finalizes
///    `OP_0 <sig1> <sig2> <redeemScript>` once both distinct cosigner signatures are present)
pub fn sign_airgap_envelope(
    envelope: &mut AirGapEnvelope,
    material: &SigningMaterial,
) -> Result<AirGapSignOutcome, String> {
    sign_airgap_envelope_with_height(envelope, None, None, material)
}

/// Signs all matching inputs of `envelope` strictly offline, enforcing `expected_network`
/// if provided and deriving the consensus branch ID locally from `ChainParams`.
pub fn sign_airgap_envelope_for_network(
    envelope: &mut AirGapEnvelope,
    expected_network: Option<Network>,
    material: &SigningMaterial,
) -> Result<AirGapSignOutcome, String> {
    sign_airgap_envelope_with_height(envelope, expected_network, None, material)
}

/// Signs all matching inputs of `envelope` strictly offline using a locally derived consensus
/// branch ID at `height_override` (or `envelope.target_height` / network default) and requiring
/// cryptographically verified previous transactions (`prev_txs`) for every input.
pub fn sign_airgap_envelope_with_height(
    envelope: &mut AirGapEnvelope,
    expected_network: Option<Network>,
    height_override: Option<i32>,
    material: &SigningMaterial,
) -> Result<AirGapSignOutcome, String> {
    if material.keys.is_empty() {
        return Err("no private keys supplied for offline signing".to_string());
    }
    let (network, mut tx, branch_id) =
        validate_airgap_envelope_with_options(envelope, expected_network, height_override, true)?;
    let secp = Secp256k1::new();

    // Precompute public keys & HASH160s for provided secret keys.
    let mut p2pkh_keys: Vec<([u8; 20], Vec<u8>, usize)> = Vec::with_capacity(material.keys.len());
    let mut compressed_keys: Vec<([u8; 33], usize)> = Vec::with_capacity(material.keys.len());
    for (key_idx, key) in material.keys.iter().enumerate() {
        let pk_bytes = key.pubkey_bytes()?;
        let pkh = hash160(&pk_bytes);
        p2pkh_keys.push((pkh, pk_bytes, key_idx));
        compressed_keys.push((key.compressed_pubkey()?, key_idx));
    }

    let mut signed_inputs_now = 0usize;

    for idx in 0..tx.vin.len() {
        let meta = &mut envelope.inputs[idx];
        let spk = decode_hex(&meta.script_pubkey_hex)
            .map_err(|_| format!("input #{idx} has invalid script_pubkey_hex"))?;

        // Skip inputs that already have a complete, verified scriptSig.
        if !tx.vin[idx].script_sig.is_empty()
            && verify_script(
                &tx.vin[idx].script_sig,
                &spk,
                &tx,
                idx,
                meta.value_zat,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            )
            .is_ok()
        {
            continue;
        }

        if is_p2pkh(&spk) {
            let expected_pkh = &spk[3..23];
            let Some((_, pubkey_bytes, key_idx)) =
                p2pkh_keys.iter().find(|(pkh, _, _)| pkh == expected_pkh)
            else {
                continue;
            };
            let sk = material.keys[*key_idx].secret_key()?;
            let sighash = signature_hash(
                &tx,
                Some(idx),
                &spk,
                meta.value_zat,
                SighashType(SIGHASH_ALL),
                branch_id,
            )
            .map_err(|err| format!("input #{idx} P2PKH sighash failed: {err}"))?;

            let sig_bytes = sign_low_s_der_all(&secp, &sighash, &sk);
            let mut script_sig = Vec::with_capacity(sig_bytes.len() + pubkey_bytes.len() + 4);
            push_minimal_data(&mut script_sig, &sig_bytes)?;
            push_minimal_data(&mut script_sig, pubkey_bytes)?;
            tx.vin[idx].script_sig = script_sig;

            verify_script(
                &tx.vin[idx].script_sig,
                &spk,
                &tx,
                idx,
                meta.value_zat,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            )
            .map_err(|err| format!("input #{idx} P2PKH self-verification failed: {err:?}"))?;

            upsert_partial_sig(
                &mut meta.signatures,
                hex_bytes(pubkey_bytes),
                hex_bytes(&sig_bytes),
            );
            meta.script_kind = Some("p2pkh".to_string());
            signed_inputs_now += 1;
            continue;
        }

        if is_p2sh(&spk) {
            let redeem_hex = meta.redeem_script_hex.as_deref().ok_or_else(|| {
                format!("input #{idx} is P2SH but missing redeem_script_hex in envelope")
            })?;
            let redeem_script = decode_hex(redeem_hex)
                .map_err(|_| format!("input #{idx} has invalid redeem_script_hex"))?;
            let expected_hash = &spk[2..22];
            if hash160(&redeem_script) != *expected_hash {
                return Err(format!(
                    "input #{idx} redeemScript HASH160 does not match scriptPubKey"
                ));
            }

            // 1. Post Quantum Hash Vault 1-of-1 (70-byte canonical redeemScript).
            if let Some((expected_commit, expected_pk)) =
                parse_pq_vault_redeem_script(&redeem_script)
            {
                let Some((_, key_idx)) = compressed_keys.iter().find(|(pk, _)| *pk == expected_pk)
                else {
                    continue;
                };
                let preimage = material
                    .pq_preimages
                    .iter()
                    .find(|p| p.commit_hash() == expected_commit)
                    .ok_or_else(|| {
                        format!(
                            "input #{idx} is a Post Quantum Hash Vault and requires the matching 32-byte secret preimage (use --pq-preimage-stdin)"
                        )
                    })?;
                let sk = material.keys[*key_idx].secret_key()?;
                sign_pq_vault_input(
                    &mut tx,
                    idx,
                    meta.value_zat,
                    branch_id,
                    &sk,
                    preimage.as_bytes(),
                    &redeem_script,
                )
                .map_err(|err| format!("input #{idx} PQ vault signing failed: {err}"))?;

                let sig_len = tx.vin[idx]
                    .script_sig
                    .first()
                    .copied()
                    .map(usize::from)
                    .unwrap_or(0);
                if sig_len > 0 && tx.vin[idx].script_sig.len() > sig_len {
                    let sig_bytes = &tx.vin[idx].script_sig[1..1 + sig_len];
                    upsert_partial_sig(
                        &mut meta.signatures,
                        hex_bytes(&expected_pk),
                        hex_bytes(sig_bytes),
                    );
                }
                meta.script_kind = Some("pq_vault_1of1".to_string());
                signed_inputs_now += 1;
                continue;
            }

            // 2. Canonical 2-of-2 P2SH Multisig (71-byte redeemScript).
            if let Some(pubkeys) = parse_2of2_redeem_script(&redeem_script) {
                if pubkeys[0] == pubkeys[1] {
                    return Err(format!(
                        "input #{idx} 2-of-2 redeemScript contains duplicate pubkeys"
                    ));
                }
                let sighash = signature_hash(
                    &tx,
                    Some(idx),
                    &redeem_script,
                    meta.value_zat,
                    SighashType(SIGHASH_ALL),
                    branch_id,
                )
                .map_err(|err| format!("input #{idx} 2-of-2 multisig sighash failed: {err}"))?;

                // Validate any pre-existing partial signatures carried in the envelope.
                let mut valid_sigs =
                    validate_2of2_partial_sigs(&secp, &sighash, &pubkeys, &meta.signatures, idx)?;

                let mut added_for_input = false;
                for &pk in &pubkeys {
                    if let Some((_, key_idx)) = compressed_keys.iter().find(|(kpk, _)| *kpk == pk) {
                        let sk = material.keys[*key_idx].secret_key()?;
                        let sig_bytes = sign_low_s_der_all(&secp, &sighash, &sk);
                        verify_partial_ecdsa_sig(&secp, &sighash, &pk, &sig_bytes)
                            .map_err(|err| format!("input #{idx} self-check failed: {err}"))?;
                        upsert_partial_sig(
                            &mut meta.signatures,
                            hex_bytes(&pk),
                            hex_bytes(&sig_bytes),
                        );
                        valid_sigs.insert(pk, sig_bytes);
                        added_for_input = true;
                    }
                }

                meta.script_kind = Some("p2sh_2of2".to_string());
                if added_for_input {
                    signed_inputs_now += 1;
                }

                // Finalize push-only `OP_0 <sig1> <sig2> <redeemScript>` once both distinct
                // cosigner signatures are present and valid.
                if let (Some(sig0), Some(sig1)) =
                    (valid_sigs.get(&pubkeys[0]), valid_sigs.get(&pubkeys[1]))
                {
                    assemble_ssp_flux_2of2_input(
                        &mut tx,
                        idx,
                        meta.value_zat,
                        branch_id,
                        (&pubkeys[0], sig0.as_slice()),
                        (&pubkeys[1], sig1.as_slice()),
                        &redeem_script,
                    )
                    .map_err(|err| format!("input #{idx} 2-of-2 finalization failed: {err}"))?;
                }
                continue;
            }

            return Err(format!(
                "input #{idx} uses an unsupported P2SH redeemScript (supported: PQ Hash Vault 1-of-1, 2-of-2 P2SH multisig)"
            ));
        }

        return Err(format!(
            "input #{idx} uses an unsupported scriptPubKey type (supported: P2PKH, P2SH)"
        ));
    }

    let encoded = tx
        .consensus_encode()
        .map_err(|err| format!("failed to encode signed transaction: {err:?}"))?;
    envelope.unsigned_tx_hex = hex_bytes(&encoded);
    envelope.consensus_branch_id = Some(branch_id);
    if let Some(h) = height_override {
        envelope.target_height = Some(h);
    }

    let status =
        verify_airgap_envelope_status_with_height(envelope, Some(network), height_override)?;
    envelope.signed = status.complete;

    if signed_inputs_now == 0 && !status.complete {
        return Err(
            "none of the supplied keys matched any unsigned input in this envelope".to_string(),
        );
    }

    Ok(AirGapSignOutcome {
        txid: status.txid,
        signed_inputs_now,
        verified_inputs: status.signed_inputs,
        total_inputs: status.total_inputs,
        complete: status.complete,
    })
}

/// Checks and (if 2-of-2 partial signatures are complete) assembles scripts on `envelope`,
/// running `verify_script(..., STANDARD_SCRIPT_VERIFY_FLAGS)` on every input.
pub fn verify_airgap_envelope_status(
    envelope: &AirGapEnvelope,
) -> Result<AirGapVerificationStatus, String> {
    verify_airgap_envelope_status_for_network(envelope, None)
}

/// Checks and assembles scripts on `envelope` while enforcing `expected_network` if supplied
/// and deriving the consensus branch ID locally from `ChainParams`.
pub fn verify_airgap_envelope_status_for_network(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
) -> Result<AirGapVerificationStatus, String> {
    verify_airgap_envelope_status_with_height(envelope, expected_network, None)
}

/// Checks and assembles scripts on `envelope` at `height_override` while enforcing
/// `expected_network` if supplied.
pub fn verify_airgap_envelope_status_with_height(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
    height_override: Option<i32>,
) -> Result<AirGapVerificationStatus, String> {
    let (_network, mut tx, branch_id) =
        validate_airgap_envelope_with_options(envelope, expected_network, height_override, false)?;
    let secp = Secp256k1::verification_only();

    let mut signed_inputs = 0usize;
    let mut errors = Vec::new();

    for (idx, meta) in envelope.inputs.iter().enumerate() {
        let spk = decode_hex(&meta.script_pubkey_hex)
            .map_err(|_| format!("input #{idx} has invalid script_pubkey_hex"))?;

        // Defensive assembly: if a 2-of-2 input has both valid partial sigs in metadata
        // but its scriptSig was not yet assembled, assemble it now.
        if tx.vin[idx].script_sig.is_empty() && is_p2sh(&spk) {
            if let Some(redeem_hex) = meta.redeem_script_hex.as_deref() {
                if let Ok(redeem_script) = decode_hex(redeem_hex) {
                    if hash160(&redeem_script) == spk[2..22] {
                        if let Some(pubkeys) = parse_2of2_redeem_script(&redeem_script) {
                            if let Ok(sighash) = signature_hash(
                                &tx,
                                Some(idx),
                                &redeem_script,
                                meta.value_zat,
                                SighashType(SIGHASH_ALL),
                                branch_id,
                            ) {
                                if let Ok(valid_sigs) = validate_2of2_partial_sigs(
                                    &secp,
                                    &sighash,
                                    &pubkeys,
                                    &meta.signatures,
                                    idx,
                                ) {
                                    if let (Some(sig0), Some(sig1)) =
                                        (valid_sigs.get(&pubkeys[0]), valid_sigs.get(&pubkeys[1]))
                                    {
                                        let _ = assemble_ssp_flux_2of2_input(
                                            &mut tx,
                                            idx,
                                            meta.value_zat,
                                            branch_id,
                                            (&pubkeys[0], sig0.as_slice()),
                                            (&pubkeys[1], sig1.as_slice()),
                                            &redeem_script,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if tx.vin[idx].script_sig.is_empty() {
            let partial = meta.signatures.len();
            if partial > 0 {
                errors.push(format!(
                    "input #{idx} is partially signed ({partial} signature(s) present)"
                ));
            } else {
                errors.push(format!("input #{idx} is unsigned"));
            }
            continue;
        }

        match verify_script(
            &tx.vin[idx].script_sig,
            &spk,
            &tx,
            idx,
            meta.value_zat,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            branch_id,
        ) {
            Ok(()) => signed_inputs += 1,
            Err(err) => errors.push(format!("input #{idx} failed script verification: {err:?}")),
        }
    }

    let raw = tx
        .consensus_encode()
        .map_err(|err| format!("failed to encode transaction: {err:?}"))?;
    let txid = tx
        .txid()
        .map(|h| hash256_to_hex(&h))
        .map_err(|err| format!("failed to compute txid: {err:?}"))?;
    let total_inputs = tx.vin.len();
    let complete = signed_inputs == total_inputs && errors.is_empty();

    Ok(AirGapVerificationStatus {
        txid,
        hex: hex_bytes(&raw),
        complete,
        signed_inputs,
        total_inputs,
        errors,
    })
}

/// Finalizes a signed `AirGapEnvelope`, requiring every input to pass
/// `verify_script(..., STANDARD_SCRIPT_VERIFY_FLAGS)`, and returns `(txid, raw_tx_hex)`.
pub fn finalize_airgap_envelope(envelope: &AirGapEnvelope) -> Result<(String, String), String> {
    finalize_airgap_envelope_for_network(envelope, None)
}

/// Finalizes a signed `AirGapEnvelope`, enforcing `expected_network` if supplied.
pub fn finalize_airgap_envelope_for_network(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
) -> Result<(String, String), String> {
    finalize_airgap_envelope_with_height(envelope, expected_network, None)
}

/// Finalizes a signed `AirGapEnvelope`, enforcing `expected_network` and optional local
/// `height_override` for consensus branch derivation.
pub fn finalize_airgap_envelope_with_height(
    envelope: &AirGapEnvelope,
    expected_network: Option<Network>,
    height_override: Option<i32>,
) -> Result<(String, String), String> {
    let status =
        verify_airgap_envelope_status_with_height(envelope, expected_network, height_override)?;
    if !status.complete {
        return Err(format!(
            "transaction is incomplete ({}/{} inputs verified): {}",
            status.signed_inputs,
            status.total_inputs,
            status.errors.join("; ")
        ));
    }
    Ok((status.txid, status.hex))
}

// ---------------------------------------------------------------------------
// Terminal UTF-8 Half-Block QR Renderer (`render_fxqr_terminal`)
// ---------------------------------------------------------------------------

/// Renders a single `FXQR` frame as a UTF-8 half-block QR code with a mandatory 4-module
/// quiet zone on all four sides and a `[Frame index/total]` header.
pub fn render_fxqr_terminal(frame: &str, index: usize, total: usize) -> Result<String, String> {
    render_fxqr_terminal_styled(frame, index, total, false)
}

/// Renders a single `FXQR` frame as a UTF-8 half-block QR code, optionally wrapping each QR
/// row in ANSI black-on-white styling (`\x1b[30;47m...\x1b[0m`) for high-contrast scanning on
/// dark terminal backgrounds.
pub fn render_fxqr_terminal_styled(
    frame: &str,
    index: usize,
    total: usize,
    ansi_contrast: bool,
) -> Result<String, String> {
    if frame.trim().is_empty() {
        return Err("cannot render empty QR frame".to_string());
    }
    let level = if frame.len() > 64 {
        EcLevel::L
    } else {
        EcLevel::M
    };
    let code = QrCode::with_error_correction_level(frame.as_bytes(), level)
        .map_err(|err| format!("failed to encode QR code: {err}"))?;
    let modules = code.width();
    let colors = code.to_colors();
    let size = modules + 2 * FXQR_QUIET_ZONE;
    let mut dark = vec![false; size * size];
    for y in 0..modules {
        for x in 0..modules {
            if colors.get(y * modules + x) == Some(&Color::Dark) {
                dark[(y + FXQR_QUIET_ZONE) * size + x + FXQR_QUIET_ZONE] = true;
            }
        }
    }

    let is_dark = |x: usize, y: usize| -> bool { y < size && dark[y * size + x] };
    let mut lines = Vec::with_capacity(size.div_ceil(2) + 2);
    lines.push(format!("[Frame {index}/{total}]"));
    for row in 0..size.div_ceil(2) {
        let mut line = String::with_capacity(size * 3);
        for x in 0..size {
            let ch = match (is_dark(x, row * 2), is_dark(x, row * 2 + 1)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            line.push(ch);
        }
        if ansi_contrast {
            lines.push(format!("\x1b[30;47m{line}\x1b[0m"));
        } else {
            lines.push(line);
        }
    }
    Ok(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Internal Helpers
// ---------------------------------------------------------------------------

pub fn classify_airgap_script(script_pubkey: &[u8], redeem_script: Option<&[u8]>) -> &'static str {
    if is_p2pkh(script_pubkey) {
        return "p2pkh";
    }
    if is_p2sh(script_pubkey) {
        if let Some(rs) = redeem_script {
            if parse_pq_vault_redeem_script(rs).is_some() {
                return "pq_vault_1of1";
            }
            if parse_2of2_redeem_script(rs).is_some() {
                return "p2sh_2of2";
            }
            if parse_pq_multisig_redeem_script(rs).is_some() {
                return "pq_vault_2of2";
            }
        }
        return "p2sh";
    }
    if script_pubkey.first() == Some(&OP_RETURN) {
        return "op_return";
    }
    "unknown"
}

fn required_signatures_for_kind(kind: &str) -> usize {
    match kind {
        "p2sh_2of2" | "pq_vault_2of2" => 2,
        _ => 1,
    }
}

fn is_p2pkh(script: &[u8]) -> bool {
    script.len() == 25
        && script[0] == OP_DUP
        && script[1] == OP_HASH160
        && script[2] == 0x14
        && script[23] == OP_EQUALVERIFY
        && script[24] == OP_CHECKSIG
}

fn is_p2sh(script: &[u8]) -> bool {
    script.len() == 23 && script[0] == OP_HASH160 && script[1] == 0x14 && script[22] == OP_EQUAL
}

fn sign_low_s_der_all(
    secp: &Secp256k1<secp256k1::All>,
    sighash: &Hash256,
    secret_key: &SecretKey,
) -> Vec<u8> {
    let msg = Message::from_digest(*sighash);
    let mut sig = secp.sign_ecdsa(&msg, secret_key);
    sig.normalize_s();
    let mut sig_bytes = sig.serialize_der().to_vec();
    sig_bytes.push(SIGHASH_ALL as u8);
    sig_bytes
}

fn verify_partial_ecdsa_sig<C: secp256k1::Verification>(
    secp: &Secp256k1<C>,
    sighash: &Hash256,
    pubkey_bytes: &[u8; 33],
    sig_with_hashtype: &[u8],
) -> Result<(), String> {
    if sig_with_hashtype.len() < 9 {
        return Err("partial signature too short".to_string());
    }
    let Some((&sighash_byte, der)) = sig_with_hashtype.split_last() else {
        return Err("partial signature is empty".to_string());
    };
    if u32::from(sighash_byte) != SIGHASH_ALL {
        return Err(format!(
            "unsupported sighash flag 0x{sighash_byte:02x} (expected SIGHASH_ALL)"
        ));
    }
    let sig = Signature::from_der(der)
        .map_err(|_| "partial signature is not valid strict DER".to_string())?;
    if sig.serialize_der().as_ref() != der {
        return Err("partial signature DER encoding is not canonical".to_string());
    }
    let mut normalized = sig;
    normalized.normalize_s();
    if normalized != sig {
        return Err("partial signature violates low-S standardness".to_string());
    }
    let pk = PublicKey::from_slice(pubkey_bytes)
        .map_err(|_| "invalid compressed secp256k1 public key".to_string())?;
    let msg = Message::from_digest(*sighash);
    secp.verify_ecdsa(&msg, &sig, &pk)
        .map_err(|_| "ECDSA partial signature verification failed".to_string())
}

fn validate_2of2_partial_sigs<C: secp256k1::Verification>(
    secp: &Secp256k1<C>,
    sighash: &Hash256,
    pubkeys: &[[u8; 33]; 2],
    partials: &[PartialSig],
    input_index: usize,
) -> Result<BTreeMap<[u8; 33], Vec<u8>>, String> {
    let mut valid = BTreeMap::new();
    for ps in partials {
        let pk_vec = decode_hex(&ps.pubkey_hex)
            .map_err(|_| format!("input #{input_index} partial sig has invalid pubkey_hex"))?;
        if pk_vec.len() != 33 {
            return Err(format!(
                "input #{input_index} partial sig pubkey must be 33-byte compressed"
            ));
        }
        let mut pk = [0u8; 33];
        pk.copy_from_slice(&pk_vec);
        if pk != pubkeys[0] && pk != pubkeys[1] {
            return Err(format!(
                "input #{input_index} partial sig pubkey is not part of this 2-of-2 redeemScript"
            ));
        }
        let sig_bytes = decode_hex(&ps.sig_hex)
            .map_err(|_| format!("input #{input_index} partial sig has invalid sig_hex"))?;
        verify_partial_ecdsa_sig(secp, sighash, &pk, &sig_bytes).map_err(|err| {
            format!("input #{input_index} invalid existing partial signature: {err}")
        })?;
        valid.insert(pk, sig_bytes);
    }
    Ok(valid)
}

fn upsert_partial_sig(list: &mut Vec<PartialSig>, pubkey_hex: String, sig_hex: String) {
    if let Some(existing) = list
        .iter_mut()
        .find(|item| item.pubkey_hex.eq_ignore_ascii_case(&pubkey_hex))
    {
        existing.sig_hex = sig_hex;
    } else {
        list.push(PartialSig {
            pubkey_hex,
            sig_hex,
        });
    }
}

fn push_minimal_data(out: &mut Vec<u8>, data: &[u8]) -> Result<(), String> {
    if data.len() < 76 {
        out.push(data.len() as u8);
    } else if data.len() <= 255 {
        out.push(OP_PUSHDATA1);
        out.push(data.len() as u8);
    } else {
        return Err("script push element exceeds 255 bytes".to_string());
    }
    out.extend_from_slice(data);
    Ok(())
}

pub fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex(input: &str) -> Result<Vec<u8>, String> {
    let s = input.trim();
    if !s.len().is_multiple_of(2) {
        return Err("hex string must have even length".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_nibble(bytes[i]).ok_or_else(|| "invalid hex character".to_string())?;
        let lo = hex_nibble(bytes[i + 1]).ok_or_else(|| "invalid hex character".to_string())?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a 64-character display-order (big-endian) txid hex string into internal `Hash256`.
pub fn parse_display_txid(input: &str) -> Result<Hash256, String> {
    let trimmed = input.trim();
    if trimmed.len() != 64 {
        return Err("txid must be 64 hex characters".to_string());
    }
    let decoded = decode_hex(trimmed)?;
    let mut hash = [0u8; 32];
    for (i, &byte) in decoded.iter().rev().enumerate() {
        hash[i] = byte;
    }
    Ok(hash)
}

fn format_flux(zat: i64) -> String {
    let sign = if zat < 0 { "-" } else { "" };
    let abs = zat.unsigned_abs();
    let whole = abs / (COIN as u64);
    let frac = abs % (COIN as u64);
    format!("{sign}{whole}.{frac:08}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_primitives::address::secret_key_to_wif;
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{TxIn, TxOut, SAPLING_VERSION_GROUP_ID};

    use crate::pq_vault::generate_pq_vault_with_preimage;
    use crate::ssp::build_sorted_2of2_script;

    fn sapling_branch_id() -> u32 {
        local_consensus_branch_id(Network::Mainnet)
    }

    fn p2pkh_spk(pubkey: &[u8]) -> Vec<u8> {
        let pkh = hash160(pubkey);
        let mut out = Vec::with_capacity(25);
        out.push(OP_DUP);
        out.push(OP_HASH160);
        out.push(0x14);
        out.extend_from_slice(&pkh);
        out.push(OP_EQUALVERIFY);
        out.push(OP_CHECKSIG);
        out
    }

    fn p2sh_spk(redeem: &[u8]) -> Vec<u8> {
        let h = hash160(redeem);
        let mut out = Vec::with_capacity(23);
        out.push(OP_HASH160);
        out.push(0x14);
        out.extend_from_slice(&h);
        out.push(OP_EQUAL);
        out
    }

    fn build_sapling_tx(inputs: Vec<OutPoint>, outputs: Vec<(i64, Vec<u8>)>) -> Transaction {
        Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: inputs
                .into_iter()
                .map(|prevout| TxIn {
                    prevout,
                    script_sig: Vec::new(),
                    sequence: u32::MAX,
                })
                .collect(),
            vout: outputs
                .into_iter()
                .map(|(value, script_pubkey)| TxOut {
                    value,
                    script_pubkey,
                })
                .collect(),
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

    fn build_prev_tx_outpoint(
        salt: u8,
        vout_index: u32,
        value_zat: i64,
        script_pubkey: Vec<u8>,
    ) -> (OutPoint, String) {
        let mut vouts = Vec::with_capacity(vout_index as usize + 1);
        for i in 0..vout_index {
            vouts.push((1_000 + i64::from(i), vec![OP_RETURN, salt]));
        }
        vouts.push((value_zat, script_pubkey));
        let prev_tx = build_sapling_tx(
            vec![OutPoint {
                hash: [salt; 32],
                index: 0,
            }],
            vouts,
        );
        let prev_txid = prev_tx.txid().expect("prev txid");
        let prev_hex = hex_bytes(&prev_tx.consensus_encode().expect("encode prev tx"));
        (
            OutPoint {
                hash: prev_txid,
                index: vout_index,
            },
            prev_hex,
        )
    }

    #[test]
    fn crc32_ieee_matches_standard_check_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
    }

    #[test]
    fn fxqr_split_out_of_order_duplicates_and_corruption_guards() {
        let payload = b"flux-airgap-payload-".repeat(40); // 800 bytes -> 5 frames at 180B
        let frames = encode_fxqr_payload_frames(&payload, DEFAULT_FXQR_CHUNK_BYTES)
            .expect("encode fxqr frames");
        assert_eq!(frames.len(), 5);
        for (i, frame) in frames.iter().enumerate() {
            assert!(frame.starts_with(&format!("FXQR:{}/5:", i + 1)));
        }

        // Feed out-of-order + duplicate identical frames.
        let mut re = FxqrReassembler::new();
        let p1 = re.feed_frame(&frames[3]).expect("frame 4");
        assert_eq!(p1.received_count, 1);
        assert_eq!(p1.total_count, 5);
        assert_eq!(p1.missing_indices, vec![1, 2, 3, 5]);
        assert!(!p1.complete);

        let p_dup = re
            .feed_frame(&frames[3])
            .expect("duplicate identical frame 4");
        assert_eq!(p_dup.received_count, 1);

        // Conflicting duplicate frame index must be rejected.
        let mut conflicting = frames[3].clone();
        let last = conflicting.pop().unwrap();
        conflicting.push(if last == 'A' { 'B' } else { 'A' });
        assert!(
            re.feed_frame(&conflicting).is_err(),
            "conflicting duplicate frame index must be rejected"
        );

        // Mismatched total must be rejected.
        let bad_total = frames[0].replacen("1/5:", "1/6:", 1);
        assert!(
            re.feed_frame(&bad_total).is_err(),
            "mismatched frame total must be rejected"
        );

        // Mismatched CRC-32 header must be rejected.
        let bad_crc = format!(
            "FXQR:1/5:DEADBEEF:{}",
            frames[0].rsplit(':').next().unwrap()
        );
        assert!(
            re.feed_frame(&bad_crc).is_err(),
            "mismatched CRC-32 must be rejected"
        );

        // Feed remaining frames out of order.
        re.feed_frame(&frames[0]).expect("frame 1");
        re.feed_frame(&frames[4]).expect("frame 5");
        re.feed_frame(&frames[2]).expect("frame 3");
        let p_done = re.feed_frame(&frames[1]).expect("frame 2");
        assert!(p_done.complete);
        assert!(p_done.missing_indices.is_empty());

        let assembled = re.assemble_bytes().expect("assemble");
        assert_eq!(assembled, payload);

        // Whole-payload CRC-32 corruption detection: corrupt one chunk while keeping header CRC.
        let mut bad_re = FxqrReassembler::new();
        let mut tampered = frames[0].clone();
        let ch = tampered.pop().unwrap();
        tampered.push(if ch == 'A' { 'B' } else { 'A' });
        bad_re.feed_frame(&tampered).expect("accept syntax");
        for f in &frames[1..] {
            bad_re.feed_frame(f).expect("feed rest");
        }
        let err = bad_re
            .assemble_bytes()
            .expect_err("corrupted payload must fail CRC-32");
        assert!(err.contains("CRC-32"));

        // MAX_FXQR_FRAMES DoS cap: reject frame claiming total > MAX_FXQR_FRAMES.
        let mut dos_re = FxqrReassembler::new();
        let dos_frame = format!(
            "FXQR:1/{}:00000000:{}",
            MAX_FXQR_FRAMES + 1,
            URL_SAFE_NO_PAD.encode(b"abcd")
        );
        assert!(
            dos_re.feed_frame(&dos_frame).is_err(),
            "total > MAX_FXQR_FRAMES must be rejected"
        );

        // Encoding payload that would exceed MAX_FXQR_FRAMES must also fail.
        let huge = vec![0x42u8; MAX_FXQR_FRAMES * MIN_FXQR_CHUNK_BYTES + 1];
        assert!(encode_fxqr_payload_frames(&huge, MIN_FXQR_CHUNK_BYTES).is_err());
    }

    #[test]
    fn airgap_p2pkh_end_to_end_roundtrip_passes_verify_script() {
        let network = Network::Mainnet;
        let sk_raw = [0x11u8; 32];
        let wif = secret_key_to_wif(&sk_raw, network, true);
        let key = ZeroizingSecretKey::from_wif(&wif, network).expect("decode wif");
        let in_spk = p2pkh_spk(&key.pubkey_bytes().expect("pubkey"));

        let dest_key = ZeroizingSecretKey::from_raw_bytes([0x22u8; 32], true).expect("dest key");
        let dest_spk = p2pkh_spk(&dest_key.pubkey_bytes().expect("dest pk"));
        let change_spk = in_spk.clone();

        let (prevout, prev_tx_hex) = build_prev_tx_outpoint(0xaa, 1, 100_000_000, in_spk.clone());
        let tx = build_sapling_tx(
            vec![prevout.clone()],
            vec![(70_000_000, dest_spk), (29_990_000, change_spk)],
        );
        let unsigned_hex = hex_bytes(&tx.consensus_encode().expect("encode tx"));

        let envelope = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: Some(sapling_branch_id()),
            target_height: None,
            unsigned_tx_hex: unsigned_hex,
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&prevout.hash),
                vout: prevout.index,
                value_zat: 100_000_000,
                script_pubkey_hex: hex_bytes(&in_spk),
                redeem_script_hex: None,
                script_kind: Some("p2pkh".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex],
            signed: false,
            change_output_indices: vec![1],
        };

        // Frame -> reverse order -> reassemble.
        let frames = encode_fxqr_frames(&envelope, DEFAULT_FXQR_CHUNK_BYTES).expect("encode");
        assert!(frames.len() >= 2);
        let reversed: Vec<String> = frames.into_iter().rev().collect();
        let mut reassembled = reassemble_fxqr_envelope(&reversed).expect("reassemble");

        // Visual inspection separates external vs change output and verifies fee.
        let inspection = inspect_envelope(&reassembled).expect("inspect");
        assert!(inspection.prevouts_verified);
        assert_eq!(inspection.total_in_zat, 100_000_000);
        assert_eq!(inspection.external_out_zat, 70_000_000);
        assert_eq!(inspection.change_out_zat, 29_990_000);
        assert_eq!(inspection.fee_zat, 10_000);
        assert_eq!(inspection.external_outputs.len(), 1);
        assert_eq!(inspection.change_outputs.len(), 1);
        assert!(inspection.warnings.is_empty());

        // Sign offline.
        let material = SigningMaterial {
            keys: vec![key],
            pq_preimages: Vec::new(),
        };
        let outcome = sign_airgap_envelope(&mut reassembled, &material).expect("sign p2pkh");
        assert!(outcome.complete);
        assert_eq!(outcome.signed_inputs_now, 1);
        assert!(reassembled.signed);

        // Re-frame signed envelope -> reassemble -> finalize -> verify_script!
        let signed_frames =
            encode_fxqr_frames(&reassembled, DEFAULT_FXQR_CHUNK_BYTES).expect("encode signed");
        let signed_env = reassemble_fxqr_envelope(&signed_frames).expect("reassemble signed");
        let (_txid, final_hex) = finalize_airgap_envelope(&signed_env).expect("finalize");
        let final_tx =
            Transaction::consensus_decode(&decode_hex(&final_hex).unwrap()).expect("decode final");
        verify_script(
            &final_tx.vin[0].script_sig,
            &in_spk,
            &final_tx,
            0,
            100_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            sapling_branch_id(),
        )
        .expect("finalized P2PKH tx must pass STANDARD_SCRIPT_VERIFY_FLAGS");
    }

    #[test]
    fn airgap_pq_vault_1of1_roundtrip_passes_verify_script() {
        let network = Network::Mainnet;
        let sk_raw = [0x33u8; 32];
        let wif = secret_key_to_wif(&sk_raw, network, true);
        let key = ZeroizingSecretKey::from_wif(&wif, network).expect("wif");
        let pubkey = key.compressed_pubkey().expect("pk");
        let preimage_bytes = [0x7au8; PQ_VAULT_PREIMAGE_LEN];
        let vault = generate_pq_vault_with_preimage(&pubkey, preimage_bytes, network)
            .expect("generate pq vault");

        let dest_key = ZeroizingSecretKey::from_raw_bytes([0x44u8; 32], true).expect("dest key");
        let dest_spk = p2pkh_spk(&dest_key.pubkey_bytes().expect("dest pk"));

        let (prevout, prev_tx_hex) =
            build_prev_tx_outpoint(0xbb, 0, 50_000_000, vault.script_pubkey.clone());
        let tx = build_sapling_tx(vec![prevout.clone()], vec![(49_990_000, dest_spk)]);
        let envelope = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: Some(sapling_branch_id()),
            target_height: None,
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&prevout.hash),
                vout: prevout.index,
                value_zat: 50_000_000,
                script_pubkey_hex: hex_bytes(&vault.script_pubkey),
                redeem_script_hex: Some(hex_bytes(&vault.redeem_script)),
                script_kind: Some("pq_vault_1of1".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex],
            signed: false,
            change_output_indices: Vec::new(),
        };

        let frames = encode_fxqr_frames(&envelope, DEFAULT_FXQR_CHUNK_BYTES).expect("frame pq");
        let mut reassembled = reassemble_fxqr_envelope(&frames).expect("reassemble pq");

        // Signing without the PQ preimage must fail with an actionable error.
        let missing_pre_material = SigningMaterial {
            keys: vec![ZeroizingSecretKey::from_wif(&wif, network).unwrap()],
            pq_preimages: Vec::new(),
        };
        assert!(
            sign_airgap_envelope(&mut reassembled, &missing_pre_material).is_err(),
            "PQ vault signing without preimage must fail"
        );

        // Signing with WIF + 32-byte PQ preimage succeeds and verifies.
        let material = SigningMaterial {
            keys: vec![key],
            pq_preimages: vec![ZeroizingPreimage::from_bytes(preimage_bytes)],
        };
        let outcome = sign_airgap_envelope(&mut reassembled, &material).expect("sign pq vault");
        assert!(outcome.complete);

        let (_txid, final_hex) = finalize_airgap_envelope(&reassembled).expect("finalize pq");
        let final_tx =
            Transaction::consensus_decode(&decode_hex(&final_hex).unwrap()).expect("decode pq tx");
        verify_script(
            &final_tx.vin[0].script_sig,
            &vault.script_pubkey,
            &final_tx,
            0,
            50_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            sapling_branch_id(),
        )
        .expect("PQ Hash Vault sweep must pass STANDARD_SCRIPT_VERIFY_FLAGS");
    }

    #[test]
    fn airgap_2of2_p2sh_multisig_two_cosigner_roundtrip_passes_verify_script() {
        let key_a = ZeroizingSecretKey::from_raw_bytes([0x55u8; 32], true).expect("key a");
        let key_b = ZeroizingSecretKey::from_raw_bytes([0x66u8; 32], true).expect("key b");
        let pk_a = key_a.compressed_pubkey().expect("pk a");
        let pk_b = key_b.compressed_pubkey().expect("pk b");
        let redeem_script = build_sorted_2of2_script(&pk_a, &pk_b).expect("2of2 redeem");
        let spk = p2sh_spk(&redeem_script);

        let dest_key = ZeroizingSecretKey::from_raw_bytes([0x77u8; 32], true).expect("dest");
        let dest_spk = p2pkh_spk(&dest_key.pubkey_bytes().unwrap());

        let (prevout, prev_tx_hex) = build_prev_tx_outpoint(0xcc, 2, 200_000_000, spk.clone());
        let tx = build_sapling_tx(vec![prevout.clone()], vec![(199_980_000, dest_spk)]);
        let envelope = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "testnet".to_string(),
            consensus_branch_id: Some(sapling_branch_id()),
            target_height: None,
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&prevout.hash),
                vout: prevout.index,
                value_zat: 200_000_000,
                script_pubkey_hex: hex_bytes(&spk),
                redeem_script_hex: Some(hex_bytes(&redeem_script)),
                script_kind: Some("p2sh_2of2".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex],
            signed: false,
            change_output_indices: Vec::new(),
        };

        // Cosigner A signs offline -> produces partial FXQR frames (not yet complete).
        let frames_0 = encode_fxqr_frames(&envelope, DEFAULT_FXQR_CHUNK_BYTES).unwrap();
        let mut env_a = reassemble_fxqr_envelope(&frames_0).unwrap();
        let out_a = sign_airgap_envelope(
            &mut env_a,
            &SigningMaterial {
                keys: vec![key_a],
                pq_preimages: Vec::new(),
            },
        )
        .expect("cosigner A sign");
        assert!(!out_a.complete);
        assert_eq!(out_a.signed_inputs_now, 1);
        assert_eq!(out_a.verified_inputs, 0);
        assert_eq!(env_a.inputs[0].signatures.len(), 1);
        assert!(finalize_airgap_envelope(&env_a).is_err());

        // Transfer via FXQR to Cosigner B -> signs offline -> finalizes 2-of-2 scriptSig.
        let frames_a = encode_fxqr_frames(&env_a, DEFAULT_FXQR_CHUNK_BYTES).unwrap();
        let mut env_b = reassemble_fxqr_envelope(&frames_a).unwrap();
        let out_b = sign_airgap_envelope(
            &mut env_b,
            &SigningMaterial {
                keys: vec![key_b],
                pq_preimages: Vec::new(),
            },
        )
        .expect("cosigner B sign");
        assert!(out_b.complete);
        assert_eq!(out_b.verified_inputs, 1);
        assert!(env_b.signed);

        // Transfer signed FXQR back -> finalize -> verify_script!
        let frames_b = encode_fxqr_frames(&env_b, DEFAULT_FXQR_CHUNK_BYTES).unwrap();
        let env_final = reassemble_fxqr_envelope(&frames_b).unwrap();
        let (_txid, final_hex) = finalize_airgap_envelope(&env_final).expect("finalize 2of2");
        let final_tx =
            Transaction::consensus_decode(&decode_hex(&final_hex).unwrap()).expect("decode 2of2");
        assert_eq!(final_tx.vin[0].script_sig[0], 0x00); // OP_0 CHECKMULTISIG dummy
        verify_script(
            &final_tx.vin[0].script_sig,
            &spk,
            &final_tx,
            0,
            200_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            sapling_branch_id(),
        )
        .expect("2-of-2 P2SH multisig must pass STANDARD_SCRIPT_VERIFY_FLAGS");
    }

    #[test]
    fn inspect_envelope_flags_prevout_mismatch_and_high_fee_and_renders_quiet_zone_qr() {
        let key = ZeroizingSecretKey::from_raw_bytes([0x88u8; 32], true).unwrap();
        let spk = p2pkh_spk(&key.pubkey_bytes().unwrap());
        let (prevout, prev_tx_hex) = build_prev_tx_outpoint(0xdd, 0, 100_000_000, spk.clone());
        let tx = build_sapling_tx(vec![prevout.clone()], vec![(10_000_000, spk.clone())]);

        // Envelope with wrong prevout txid and huge fee (90% of input).
        let tampered = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: Some(sapling_branch_id()),
            target_height: None,
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&[0xee; 32]), // mismatched!
                vout: 0,
                value_zat: 100_000_000,
                script_pubkey_hex: hex_bytes(&spk),
                redeem_script_hex: None,
                script_kind: Some("p2pkh".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex],
            signed: false,
            change_output_indices: Vec::new(),
        };

        let inspection = inspect_envelope(&tampered).expect("inspect tampered");
        assert!(!inspection.prevouts_verified);
        assert!(inspection
            .warnings
            .iter()
            .any(|w| w.contains("prevout mismatch")));

        // Signing a tampered envelope MUST fail closed.
        let mut tampered_clone = tampered.clone();
        assert!(sign_airgap_envelope(
            &mut tampered_clone,
            &SigningMaterial {
                keys: vec![key],
                pq_preimages: Vec::new(),
            }
        )
        .is_err());

        // High fee warning when prevout matches.
        let mut high_fee = tampered;
        high_fee.inputs[0].txid = hash256_to_hex(&prevout.hash);
        let hi_inspection = inspect_envelope(&high_fee).expect("inspect high fee");
        assert!(hi_inspection.prevouts_verified);
        assert!(hi_inspection
            .warnings
            .iter()
            .any(|w| w.contains("High network fee")));

        // Terminal QR renderer preserves 4-module quiet zone & [Frame 1/3] header.
        let qr = render_fxqr_terminal("FXQR:1/3:CBF43926:SGVsbG8", 1, 3).expect("render qr");
        let lines: Vec<&str> = qr.lines().collect();
        assert_eq!(lines[0], "[Frame 1/3]");
        // Top 2 half-block rows (= 4 modules) and bottom 2 half-block rows are blank quiet zone.
        assert!(lines[1].chars().all(|c| c == ' '));
        assert!(lines[2].chars().all(|c| c == ' '));
        assert!(lines[lines.len() - 1].chars().all(|c| c == ' '));
        assert!(lines[lines.len() - 2].chars().all(|c| c == ' '));
        // Left 4 columns and right 4 columns of every QR row are blank quiet zone.
        for row in &lines[1..] {
            let chars: Vec<char> = row.chars().collect();
            assert!(chars[..FXQR_QUIET_ZONE].iter().all(|&c| c == ' '));
            assert!(chars[chars.len() - FXQR_QUIET_ZONE..]
                .iter()
                .all(|&c| c == ' '));
        }
    }

    #[test]
    fn airgap_rejects_legacy_non_overwintered_and_shielded_transactions() {
        use fluxd_primitives::transaction::{
            JoinSplit, OutputDescription, SpendDescription, SproutProof,
        };

        let network = Network::Mainnet;
        let wif = secret_key_to_wif(&[0x29u8; 32], network, true);
        let key = ZeroizingSecretKey::from_wif(&wif, network).expect("wif");
        let spk = p2pkh_spk(&key.pubkey_bytes().unwrap());
        let (prevout, prev_tx_hex) = build_prev_tx_outpoint(0x12, 0, 50_000_000, spk.clone());
        let make_envelope = |tx: &Transaction| AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: None,
            target_height: None,
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&prevout.hash),
                vout: 0,
                value_zat: 50_000_000,
                script_pubkey_hex: hex_bytes(&spk),
                redeem_script_hex: None,
                script_kind: Some("p2pkh".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex.clone()],
            signed: false,
            change_output_indices: Vec::new(),
        };

        let assert_all_rejected = |label: &str, env: AirGapEnvelope| {
            assert!(
                validate_airgap_envelope(&env, Some(network)).is_err(),
                "{label}: validate_airgap_envelope must reject"
            );
            assert!(
                inspect_envelope(&env).is_err(),
                "{label}: inspect_envelope must reject"
            );
            let mut env_for_sign = env;
            let k = ZeroizingSecretKey::from_wif(&wif, network).expect("wif");
            assert!(
                sign_airgap_envelope(
                    &mut env_for_sign,
                    &SigningMaterial {
                        keys: vec![k],
                        pq_preimages: Vec::new(),
                    },
                )
                .is_err(),
                "{label}: sign_airgap_envelope must reject"
            );
        };

        // 1. Legacy v1 non-overwintered transaction MUST be rejected.
        let legacy_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: prevout.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 49_990_000,
                script_pubkey: spk.clone(),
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
        };
        assert_all_rejected("legacy v1", make_envelope(&legacy_tx));

        // 2. Nonzero value_balance MUST be rejected.
        let mut vb_tx = build_sapling_tx(vec![prevout.clone()], vec![(49_990_000, spk.clone())]);
        vb_tx.value_balance = 10_000;
        assert_all_rejected("nonzero value_balance", make_envelope(&vb_tx));

        // 3. Shielded spends MUST be rejected.
        let mut spend_tx = build_sapling_tx(vec![prevout.clone()], vec![(49_990_000, spk.clone())]);
        spend_tx.shielded_spends.push(SpendDescription {
            cv: [0u8; 32],
            anchor: [0u8; 32],
            nullifier: [1u8; 32],
            rk: [0u8; 32],
            zkproof: [0u8; 192],
            spend_auth_sig: [0u8; 64],
        });
        assert_all_rejected("shielded_spends", make_envelope(&spend_tx));

        // 4. Shielded outputs MUST be rejected.
        let mut out_tx = build_sapling_tx(vec![prevout.clone()], vec![(49_990_000, spk.clone())]);
        out_tx.shielded_outputs.push(OutputDescription {
            cv: [0u8; 32],
            cm: [0u8; 32],
            ephemeral_key: [0u8; 32],
            enc_ciphertext: [0u8; 580],
            out_ciphertext: [0u8; 80],
            zkproof: [0u8; 192],
        });
        assert_all_rejected("shielded_outputs", make_envelope(&out_tx));

        // 5. Sprout JoinSplits MUST be rejected.
        let mut js_tx = build_sapling_tx(vec![prevout.clone()], vec![(49_990_000, spk.clone())]);
        js_tx.join_splits.push(JoinSplit {
            vpub_old: 0,
            vpub_new: 0,
            anchor: [0u8; 32],
            nullifiers: [[0u8; 32]; 2],
            commitments: [[0u8; 32]; 2],
            ephemeral_key: [0u8; 32],
            random_seed: [0u8; 32],
            macs: [[0u8; 32]; 2],
            proof: SproutProof::Groth([0u8; 192]),
            ciphertexts: [[0u8; 601]; 2],
        });
        assert_all_rejected("join_splits", make_envelope(&js_tx));
    }

    #[test]
    fn airgap_verifies_change_ownership_ignores_untrusted_branch_id_and_computes_summary_digest() {
        let network = Network::Mainnet;
        let in_key = ZeroizingSecretKey::from_raw_bytes([0x31u8; 32], true).unwrap();
        let change_key = ZeroizingSecretKey::from_raw_bytes([0x32u8; 32], true).unwrap();
        let attacker_key = ZeroizingSecretKey::from_raw_bytes([0x33u8; 32], true).unwrap();

        let in_spk = p2pkh_spk(&in_key.pubkey_bytes().unwrap());
        let change_spk = p2pkh_spk(&change_key.pubkey_bytes().unwrap());
        let attacker_spk = p2pkh_spk(&attacker_key.pubkey_bytes().unwrap());

        let (prevout, prev_tx_hex) = build_prev_tx_outpoint(0xab, 0, 100_000_000, in_spk.clone());
        let tx = build_sapling_tx(
            vec![prevout.clone()],
            vec![(60_000_000, attacker_spk), (39_990_000, change_spk)],
        );

        // Online host maliciously marks BOTH outputs as change AND supplies a bogus branch ID!
        let mut envelope = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: Some(0xdead_beef),
            target_height: None,
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&prevout.hash),
                vout: 0,
                value_zat: 100_000_000,
                script_pubkey_hex: hex_bytes(&in_spk),
                redeem_script_hex: None,
                script_kind: Some("p2pkh".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex],
            signed: false,
            change_output_indices: vec![0, 1],
        };

        // Without local keys, neither output matches input scriptPubKey -> BOTH treated as external + warnings!
        let no_key_insp = inspect_envelope(&envelope).expect("inspect without keys");
        assert_eq!(no_key_insp.external_outputs.len(), 2);
        assert_eq!(no_key_insp.change_outputs.len(), 0);
        assert!(no_key_insp
            .warnings
            .iter()
            .any(|w| w.contains("Unverified change claim on output #0")));
        assert!(no_key_insp
            .warnings
            .iter()
            .any(|w| w.contains("Unverified change claim on output #1")));
        assert!(no_key_insp
            .warnings
            .iter()
            .any(|w| w.contains("0xdeadbeef")));
        assert_eq!(no_key_insp.summary_digest.len(), 64);

        // With local keys [in_key, change_key], output #1 is verified change, while forged output #0 remains external!
        let local_keys = [
            ZeroizingSecretKey::from_raw_bytes([0x31u8; 32], true).unwrap(),
            ZeroizingSecretKey::from_raw_bytes([0x32u8; 32], true).unwrap(),
        ];
        let keyed_insp =
            inspect_envelope_with_keys(&envelope, Some(network), Some(&local_keys)).expect("keyed");
        assert_eq!(keyed_insp.external_outputs.len(), 1);
        assert_eq!(keyed_insp.external_outputs[0].index, 0);
        assert!(!keyed_insp.external_outputs[0].is_change);
        assert_eq!(keyed_insp.change_outputs.len(), 1);
        assert_eq!(keyed_insp.change_outputs[0].index, 1);
        assert!(keyed_insp.change_outputs[0].is_change);
        assert!(keyed_insp
            .warnings
            .iter()
            .any(|w| w.contains("Unverified change claim on output #0")));
        assert!(!keyed_insp
            .warnings
            .iter()
            .any(|w| w.contains("Unverified change claim on output #1")));
        assert_ne!(
            no_key_insp.summary_digest, keyed_insp.summary_digest,
            "summary_digest must commit to verified is_change classification"
        );
        assert!(format_inspection_summary(&keyed_insp).contains(&keyed_insp.summary_digest));

        // Network mismatch must fail closed.
        assert!(
            inspect_envelope_with_keys(&envelope, Some(Network::Testnet), Some(&local_keys))
                .is_err()
        );
        assert!(sign_airgap_envelope_for_network(
            &mut envelope,
            Some(Network::Testnet),
            &SigningMaterial {
                keys: vec![ZeroizingSecretKey::from_raw_bytes([0x31u8; 32], true).unwrap()],
                pq_preimages: Vec::new(),
            },
        )
        .is_err());

        // Signing ignores bogus 0xdeadbeef branch ID and produces a valid signature under real mainnet branch ID!
        let outcome = sign_airgap_envelope_for_network(
            &mut envelope,
            Some(network),
            &SigningMaterial {
                keys: vec![in_key],
                pq_preimages: Vec::new(),
            },
        )
        .expect("sign using local branch id");
        assert!(outcome.complete);
        assert_eq!(
            envelope.consensus_branch_id,
            Some(local_consensus_branch_id(network))
        );
        let (_txid, final_hex) =
            finalize_airgap_envelope_for_network(&envelope, Some(network)).expect("finalize");
        let final_tx = Transaction::consensus_decode(&decode_hex(&final_hex).unwrap()).unwrap();
        verify_script(
            &final_tx.vin[0].script_sig,
            &in_spk,
            &final_tx,
            0,
            100_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            local_consensus_branch_id(network),
        )
        .expect("signature must verify under real local mainnet branch ID, not 0xdeadbeef");
    }

    #[test]
    fn airgap_foreign_presigned_input_cannot_spoof_verified_change() {
        let network = Network::Mainnet;
        let branch_id = local_consensus_branch_id(network);
        let secp = Secp256k1::new();

        let attacker_key = ZeroizingSecretKey::from_raw_bytes([0x41u8; 32], true).unwrap();
        let victim_key = ZeroizingSecretKey::from_raw_bytes([0x42u8; 32], true).unwrap();

        let attacker_pub = attacker_key.pubkey_bytes().unwrap();
        let victim_pub = victim_key.pubkey_bytes().unwrap();
        let attacker_spk = p2pkh_spk(&attacker_pub);
        let victim_spk = p2pkh_spk(&victim_pub);

        let (attacker_prev, attacker_prev_hex) =
            build_prev_tx_outpoint(0x11, 0, 10_000, attacker_spk.clone());
        let (victim_prev, victim_prev_hex) =
            build_prev_tx_outpoint(0x22, 1, 1_000_000_000, victim_spk.clone());

        // Compromised online host builds a 2-input tx:
        //   Input #0: attacker dust UTXO (pre-signed with valid SIGHASH_ALL scriptSig)
        //   Input #1: victim 10 FLUX UTXO (unsigned)
        //   Output #0: 9.9999 FLUX paying attacker's scriptPubKey, falsely marked as [CHANGE]!
        let mut tx = build_sapling_tx(
            vec![attacker_prev.clone(), victim_prev.clone()],
            vec![(999_990_000, attacker_spk.clone())],
        );
        let attacker_sighash = signature_hash(
            &tx,
            Some(0),
            &attacker_spk,
            10_000,
            SighashType(SIGHASH_ALL),
            branch_id,
        )
        .expect("attacker sighash");
        let attacker_sig = sign_low_s_der_all(
            &secp,
            &attacker_sighash,
            &attacker_key.secret_key().unwrap(),
        );
        let mut attacker_script_sig = Vec::new();
        push_minimal_data(&mut attacker_script_sig, &attacker_sig).unwrap();
        push_minimal_data(&mut attacker_script_sig, &attacker_pub).unwrap();
        tx.vin[0].script_sig = attacker_script_sig;

        // Confirm the attacker's pre-signed input genuinely passes verify_script.
        verify_script(
            &tx.vin[0].script_sig,
            &attacker_spk,
            &tx,
            0,
            10_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            branch_id,
        )
        .expect("attacker pre-signed input must verify");

        let envelope = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: Some(branch_id),
            target_height: None,
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![
                AirGapInputMeta {
                    txid: hash256_to_hex(&attacker_prev.hash),
                    vout: attacker_prev.index,
                    value_zat: 10_000,
                    script_pubkey_hex: hex_bytes(&attacker_spk),
                    redeem_script_hex: None,
                    script_kind: Some("p2pkh".to_string()),
                    signatures: Vec::new(),
                },
                AirGapInputMeta {
                    txid: hash256_to_hex(&victim_prev.hash),
                    vout: victim_prev.index,
                    value_zat: 1_000_000_000,
                    script_pubkey_hex: hex_bytes(&victim_spk),
                    redeem_script_hex: None,
                    script_kind: Some("p2pkh".to_string()),
                    signatures: Vec::new(),
                },
            ],
            prev_txs: vec![attacker_prev_hex, victim_prev_hex],
            signed: false,
            change_output_indices: vec![0],
        };

        // Cold signer inspects using ONLY victim's signing keys: attacker output #0 MUST be classified
        // as an EXTERNAL recipient with warnings for BOTH foreign input #0 and unverified change #0.
        let victim_keys = [ZeroizingSecretKey::from_raw_bytes([0x42u8; 32], true).unwrap()];
        let insp =
            inspect_envelope_with_keys(&envelope, Some(network), Some(&victim_keys)).expect("insp");
        assert!(insp.inputs[0].script_verified);
        assert_eq!(
            insp.change_outputs.len(),
            0,
            "pre-signed foreign attacker input must never validate attacker output as change"
        );
        assert_eq!(insp.external_outputs.len(), 1);
        assert_eq!(insp.external_outputs[0].index, 0);
        assert!(!insp.external_outputs[0].is_change);
        assert!(insp
            .warnings
            .iter()
            .any(|w| w.contains("Input #0 is NOT owned by the provided local signing keys")));
        assert!(insp
            .warnings
            .iter()
            .any(|w| w.contains("Unverified change claim on output #0")));
    }

    #[test]
    fn airgap_requires_verified_prev_txs_for_signing_and_detects_forged_prevout_values() {
        let key = ZeroizingSecretKey::from_raw_bytes([0x91u8; 32], true).unwrap();
        let in_spk = p2pkh_spk(&key.pubkey_bytes().unwrap());
        let dest_key = ZeroizingSecretKey::from_raw_bytes([0x92u8; 32], true).unwrap();
        let dest_spk = p2pkh_spk(&dest_key.pubkey_bytes().unwrap());

        let (prevout, prev_tx_hex) = build_prev_tx_outpoint(0x71, 0, 500_000_000, in_spk.clone());
        let tx = build_sapling_tx(vec![prevout.clone()], vec![(49_990_000, dest_spk)]);

        // 1. Legacy envelope without prev_txs: inspect warns loudly, signing MUST refuse.
        let mut missing_prev = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: None,
            target_height: None,
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&prevout.hash),
                vout: 0,
                value_zat: 50_000_000,
                script_pubkey_hex: hex_bytes(&in_spk),
                redeem_script_hex: None,
                script_kind: Some("p2pkh".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: Vec::new(),
            signed: false,
            change_output_indices: Vec::new(),
        };
        let insp_missing = inspect_envelope(&missing_prev).expect("inspect legacy");
        assert!(!insp_missing.prevouts_verified);
        assert!(insp_missing
            .warnings
            .iter()
            .any(|w| w.contains("UNVERIFIED PREVOUT")));
        let sign_err = sign_airgap_envelope(
            &mut missing_prev,
            &SigningMaterial {
                keys: vec![ZeroizingSecretKey::from_raw_bytes([0x91u8; 32], true).unwrap()],
                pq_preimages: Vec::new(),
            },
        )
        .expect_err("must refuse signing without embedded prev_txs");
        assert!(sign_err.contains("missing from envelope prev_txs"));

        // 2. Compromised host lies about input value (claims 0.5 FLUX instead of real 5.0 FLUX):
        //    embedded prev_tx catches the 4.5 FLUX hidden fee inflation on both inspect and sign!
        let mut forged_value = missing_prev;
        forged_value.prev_txs = vec![prev_tx_hex];
        let insp_forged = inspect_envelope(&forged_value).expect("inspect forged");
        assert!(!insp_forged.prevouts_verified);
        assert!(insp_forged
            .warnings
            .iter()
            .any(|w| w.contains("UNVERIFIED PREVOUT VALUE MISMATCH")));
        let forged_err = sign_airgap_envelope(
            &mut forged_value,
            &SigningMaterial {
                keys: vec![key],
                pq_preimages: Vec::new(),
            },
        )
        .expect_err("must refuse signing forged prevout value");
        assert!(forged_err.contains("forged prevout value"));
    }

    #[test]
    fn airgap_flags_single_use_p2sh_and_pq_vault_change_reuse_and_displays_target_epoch() {
        let network = Network::Mainnet;
        let key = ZeroizingSecretKey::from_raw_bytes([0x93u8; 32], true).unwrap();
        let pk = key.compressed_pubkey().unwrap();
        let preimage = [0x55u8; PQ_VAULT_PREIMAGE_LEN];
        let vault = generate_pq_vault_with_preimage(&pk, preimage, network).unwrap();

        let dest_key = ZeroizingSecretKey::from_raw_bytes([0x94u8; 32], true).unwrap();
        let dest_spk = p2pkh_spk(&dest_key.pubkey_bytes().unwrap());

        let (prevout, prev_tx_hex) =
            build_prev_tx_outpoint(0x72, 0, 100_000_000, vault.script_pubkey.clone());
        // Output #1 sends change BACK to the spent PQ vault P2SH script!
        let tx = build_sapling_tx(
            vec![prevout.clone()],
            vec![
                (60_000_000, dest_spk),
                (39_990_000, vault.script_pubkey.clone()),
            ],
        );

        let envelope = AirGapEnvelope {
            version: FXPS_VERSION,
            network: "mainnet".to_string(),
            consensus_branch_id: None,
            target_height: Some(2_020_000),
            unsigned_tx_hex: hex_bytes(&tx.consensus_encode().unwrap()),
            inputs: vec![AirGapInputMeta {
                txid: hash256_to_hex(&prevout.hash),
                vout: 0,
                value_zat: 100_000_000,
                script_pubkey_hex: hex_bytes(&vault.script_pubkey),
                redeem_script_hex: Some(hex_bytes(&vault.redeem_script)),
                script_kind: Some("pq_vault_1of1".to_string()),
                signatures: Vec::new(),
            }],
            prev_txs: vec![prev_tx_hex],
            signed: false,
            change_output_indices: vec![1],
        };

        let insp = inspect_envelope_with_options(&envelope, Some(network), Some(&[key]), None)
            .expect("inspect pq reuse");
        assert!(insp.change_outputs.is_empty());
        assert_eq!(insp.external_outputs.len(), 2);
        assert!(insp
            .warnings
            .iter()
            .any(|w| w.contains("Single-use vault reuse warning")));
        assert!(insp
            .warnings
            .iter()
            .any(|w| w.contains("NOT marked as safe verified change")));
        assert_eq!(insp.consensus_target_height, 2_020_000);
        let summary = format_inspection_summary(&insp);
        assert!(summary.contains(&insp.consensus_epoch_name));
        assert!(summary.contains("height 2020000"));
        assert!(summary.contains(&format!("0x{:08x}", insp.consensus_branch_id)));

        // Overriding height to genesis (0) selects Base epoch (branch_id 0); overriding to LWMA
        // selects LWMA epoch with the Sapling branch ID.
        let base_insp = inspect_envelope_with_options(&envelope, Some(network), None, Some(0))
            .expect("inspect base height");
        assert_eq!(base_insp.consensus_target_height, 0);
        assert_eq!(base_insp.consensus_epoch_name, "Base");
        assert_eq!(base_insp.consensus_branch_id, 0);
        assert_ne!(base_insp.consensus_branch_id, insp.consensus_branch_id);

        let lwma_height = chain_params(network).consensus.upgrades
            [fluxd_consensus::upgrades::UpgradeIndex::Lwma.as_usize()]
        .activation_height;
        let lwma_insp =
            inspect_envelope_with_options(&envelope, Some(network), None, Some(lwma_height))
                .expect("inspect lwma height");
        assert_eq!(lwma_insp.consensus_target_height, lwma_height);
        assert_eq!(lwma_insp.consensus_epoch_name, "LWMA");
        assert_eq!(lwma_insp.consensus_branch_id, insp.consensus_branch_id);
    }
}
