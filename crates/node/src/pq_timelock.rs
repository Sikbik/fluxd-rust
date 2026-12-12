//! Single-use P2SH inheritance and clawback vaults. Each spend reveals the
//! redeem script, public keys and the chosen branch's preimage at broadcast.
//! A timelock restricts when a branch can spend. It does not hide a spend.
//!
//! ## Zero-Fork Flux v9.1.0 Consensus Design (BIP 65 `OP_CHECKLOCKTIMEVERIFY`)
//! C++ `fluxd` v9.1.0 (Zcash / Bitcoin 0.11.2 lineage) enforces BIP 65
//! `OP_CHECKLOCKTIMEVERIFY` (`0xb1`) under both `STANDARD_SCRIPT_VERIFY_FLAGS`
//! and `BLOCK_SCRIPT_VERIFY_FLAGS`. Opcode `0xb2` remains `OP_NOP3` (BIP 68/112
//! relative sequence locks were never activated on Flux; executing `0xb2` fails
//! `SCRIPT_VERIFY_DISCOURAGE_UPGRADABLE_NOPS` in mempools and acts as a no-op
//! in blocks).
//!
//! Consequently, **both** vault constructions below enforce their time-lock
//! branch with consensus-native BIP 65 `OP_CHECKLOCKTIMEVERIFY` (`0xb1`) inside
//! standard P2SH (`t3...` on mainnet, `t2...` on testnet/regtest):
//!
//! ### 1. PQ Dead-Man's Switch / Inheritance Vault (`PqInheritanceVaultSpec`)
//! ```text
//! redeemScript (146..=151 bytes, standard P2SH):
//!   OP_IF
//!     OP_SHA256 <32B owner_commit> OP_EQUALVERIFY <33B owner_pubkey> OP_CHECKSIG
//!   OP_ELSE
//!     <locktime_scriptnum> OP_CHECKLOCKTIMEVERIFY OP_DROP
//!     OP_SHA256 <32B heir_commit> OP_EQUALVERIFY <33B heir_pubkey> OP_CHECKSIG
//!   OP_ENDIF
//! ```
//! - **Owner branch (`OP_1`)**: Spends immediately at any block height or time.
//! - **Heir branch (`OP_0`)**: Mathematically unspendable until `tx.lock_time >= locktime`
//!   (in matching block-height `< 500_000_000` or UNIX-timestamp `>= 500_000_000` domain)
//!   and `tx.vin[i].sequence < 0xffffffff`.
//!
//! ### 2. PQ Anti-Theft / Time-Locked Clawback Vault (`PqClawbackVaultSpec`)
//! ```text
//! redeemScript (146..=151 bytes, standard P2SH):
//!   OP_IF
//!     OP_SHA256 <32B emergency_commit> OP_EQUALVERIFY <33B emergency_pubkey> OP_CHECKSIG
//!   OP_ELSE
//!     <unlock_locktime_scriptnum> OP_CHECKLOCKTIMEVERIFY OP_DROP
//!     OP_SHA256 <32B hot_commit> OP_EQUALVERIFY <33B hot_pubkey> OP_CHECKSIG
//!   OP_ENDIF
//! ```
//! - `unlock_locktime = creation_height + delay_blocks` (validated `< 500_000_000`).
//! - **Emergency clawback branch (`OP_1`)**: Cold emergency key + 256-bit emergency
//!   preimage can sweep funds **immediately** at any time to a safe PQ address.
//! - **Hot delayed branch (`OP_0`)**: Hot key + 256-bit hot preimage cannot spend
//!   before `unlock_locktime` under live mainnet consensus.
//!
//! ## Standardness Guarantees (`STANDARD_SCRIPT_VERIFY_FLAGS`)
//! - Redeem script: 146..=151 bytes (`<= 520` B `MAX_SCRIPT_ELEMENT_SIZE`)
//! - P2SH sigops: 2 (`<= 15` `MAX_P2SH_SIGOPS`)
//! - Push-only `scriptSig`: ~254..=262 bytes (`<= 1,650` B standard limit)
//! - Canonical minimal CScriptNum encoding (`MINIMALDATA`), low-S strict DER
//!   (`LOW_S` + `STRICTENC`), exact single-element `CLEANSTACK`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_primitives::address::{script_pubkey_to_address, secret_key_to_wif, wif_to_secret_key};
use fluxd_primitives::hash::sha256;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{
    is_push_only, script_sigop_count, verify_script, MAX_SCRIPT_ELEMENT_SIZE,
    STANDARD_SCRIPT_VERIFY_FLAGS,
};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
#[cfg(test)]
use secp256k1::Secp256k1;
use secp256k1::{Message, PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::mempool::Mempool;
use crate::pq_vault::{
    parse_pq_vault_redeem_script, pq_vault_script_pubkey, PQ_VAULT_PREIMAGE_LEN,
    PQ_VAULT_REDEEM_SCRIPT_LEN,
};
use crate::ssp::{hex_decode, hex_encode};
use crate::wallet::{StagedPrivateFile, Wallet};

pub const PQ_TIMELOCK_VAULTS_FILE_NAME: &str = "pq_timelock_vaults.json";
pub const PQ_TIMELOCK_SEAL_AAD: &[u8] = b"fluxd-pq-timelock-v1";
pub const LOCKTIME_THRESHOLD: u32 = 500_000_000;
pub const CLTV_NON_FINAL_SEQUENCE: u32 = 0xffff_fffe;
pub const PQ_TIMELOCK_MIN_REDEEM_LEN: usize = 146;
pub const PQ_TIMELOCK_MAX_REDEEM_LEN: usize = 151;
pub const PQ_TIMELOCK_SIGOPS: usize = 2;

const OP_0: u8 = 0x00;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_1NEGATE: u8 = 0x4f;
const OP_1: u8 = 0x51;
const OP_16: u8 = 0x60;
const OP_IF: u8 = 0x63;
const OP_ELSE: u8 = 0x67;
const OP_ENDIF: u8 = 0x68;
const OP_DROP: u8 = 0x75;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_SHA256: u8 = 0xa8;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKLOCKTIMEVERIFY: u8 = 0xb1;

/// Locktime domain per BIP 65 / Bitcoin consensus (`< 500_000_000` = block height,
/// `>= 500_000_000` = UNIX timestamp in seconds).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocktimeKind {
    BlockHeight,
    UnixTimestamp,
}

impl LocktimeKind {
    pub fn from_locktime(locktime: u32) -> Self {
        if locktime < LOCKTIME_THRESHOLD {
            Self::BlockHeight
        } else {
            Self::UnixTimestamp
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BlockHeight => "block_height",
            Self::UnixTimestamp => "unix_timestamp",
        }
    }
}

/// Vault category persisted in `pq_timelock_vaults.json`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PqTimelockVaultKind {
    Inheritance,
    Clawback,
}

impl PqTimelockVaultKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Inheritance => "inheritance",
            Self::Clawback => "clawback",
        }
    }
}

/// Spending branch selector for PQ time-locked vaults.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelockSpendBranch {
    /// Immediate `OP_1` branch of a `PqInheritanceVaultSpec` (owner spend / rollover).
    Owner,
    /// CLTV-locked `OP_0` branch of a `PqInheritanceVaultSpec` (heir recovery after `locktime`).
    Heir,
    /// Immediate `OP_1` branch of a `PqClawbackVaultSpec` (instant cold emergency clawback).
    Emergency,
    /// CLTV-locked `OP_0` branch of a `PqClawbackVaultSpec` (hot key spend after `unlock_locktime`).
    HotDelayed,
}

impl TimelockSpendBranch {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" => Ok(Self::Owner),
            "heir" => Ok(Self::Heir),
            "emergency" => Ok(Self::Emergency),
            "hot" | "hot_delayed" | "hotdelayed" => Ok(Self::HotDelayed),
            other => Err(format!(
                "invalid branch '{other}' (expected: owner | heir | emergency | hot)"
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Heir => "heir",
            Self::Emergency => "emergency",
            Self::HotDelayed => "hot",
        }
    }

    pub fn is_immediate(&self) -> bool {
        matches!(self, Self::Owner | Self::Emergency)
    }

    pub fn is_delayed(&self) -> bool {
        !self.is_immediate()
    }

    pub fn matches_kind(&self, kind: PqTimelockVaultKind) -> bool {
        match kind {
            PqTimelockVaultKind::Inheritance => matches!(self, Self::Owner | Self::Heir),
            PqTimelockVaultKind::Clawback => matches!(self, Self::Emergency | Self::HotDelayed),
        }
    }
}

/// Encodes an integer into minimal little-endian signed `CScriptNum` bytes
/// matching C++ `CScriptNum::serialize` and `SCRIPT_VERIFY_MINIMALDATA`.
pub fn encode_script_num_bytes(value: i64) -> Vec<u8> {
    if value == 0 {
        return Vec::new();
    }
    let neg = value < 0;
    let mut abs_value = value.unsigned_abs();
    let mut out = Vec::with_capacity(9);
    while abs_value > 0 {
        out.push((abs_value & 0xff) as u8);
        abs_value >>= 8;
    }
    if (out[out.len() - 1] & 0x80) != 0 {
        out.push(if neg { 0x80 } else { 0x00 });
    } else if neg {
        let last = out.len() - 1;
        out[last] |= 0x80;
    }
    out
}

/// Appends the canonical minimal Bitcoin Script push for `value` (`OP_0`, `OP_1NEGATE`,
/// `OP_1..=OP_16`, or minimal little-endian signed bytes) so `SCRIPT_VERIFY_MINIMALDATA`
/// passes for every block height, timestamp, and numeric operand.
pub fn push_script_num(out: &mut Vec<u8>, value: i64) {
    if value == -1 {
        out.push(OP_1NEGATE);
    } else if value == 0 {
        out.push(OP_0);
    } else if (1..=16).contains(&value) {
        out.push(OP_1 + (value as u8 - 1));
    } else {
        let bytes = encode_script_num_bytes(value);
        debug_assert!(bytes.len() < 76);
        out.push(bytes.len() as u8);
        out.extend_from_slice(&bytes);
    }
}

/// Reads a single minimal `CScriptNum` push (up to 5 bytes, matching BIP 65 CLTV)
/// at `*pc` and advances `*pc`.
fn read_minimal_script_num(script: &[u8], pc: &mut usize) -> Option<i64> {
    let &opcode = script.get(*pc)?;
    *pc += 1;
    match opcode {
        OP_0 => Some(0),
        OP_1NEGATE => Some(-1),
        OP_1..=OP_16 => Some((opcode - OP_1 + 1) as i64),
        1..=5 => {
            let len = opcode as usize;
            let bytes = script.get(*pc..*pc + len)?;
            *pc += len;
            // Enforce MINIMALDATA push and CScriptNum rules:
            // - 1-byte values 1..=16 or 0x81 must have used OP_1..=OP_16 / OP_1NEGATE.
            if len == 1 && ((1..=16).contains(&bytes[0]) || bytes[0] == 0x81) {
                return None;
            }
            let last = bytes[len - 1];
            if (last & 0x7f) == 0 && (len <= 1 || (bytes[len - 2] & 0x80) == 0) {
                return None;
            }
            let mut result: u64 = 0;
            for (i, &b) in bytes.iter().enumerate() {
                result |= (b as u64) << (8 * i);
            }
            if (last & 0x80) != 0 {
                let sign_bit = 0x80u64 << (8 * (len - 1));
                Some(-((result & !sign_bit) as i64))
            } else {
                Some(result as i64)
            }
        }
        _ => None,
    }
}

/// Appends a minimal push operation for arbitrary byte slices (`<= MAX_SCRIPT_ELEMENT_SIZE`),
/// satisfying `SCRIPT_VERIFY_MINIMALDATA`.
fn push_minimal_data(out: &mut Vec<u8>, data: &[u8]) -> Result<(), String> {
    if data.len() > MAX_SCRIPT_ELEMENT_SIZE {
        return Err(format!(
            "script push element {} bytes exceeds MAX_SCRIPT_ELEMENT_SIZE ({MAX_SCRIPT_ELEMENT_SIZE})",
            data.len()
        ));
    }
    if data.is_empty() {
        out.push(OP_0);
        return Ok(());
    }
    if data.len() == 1 {
        let b = data[0];
        if (1..=16).contains(&b) {
            out.push(OP_1 + (b - 1));
            return Ok(());
        }
        if b == 0x81 {
            out.push(OP_1NEGATE);
            return Ok(());
        }
    }
    if data.len() <= 75 {
        out.push(data.len() as u8);
    } else if data.len() <= 255 {
        out.push(OP_PUSHDATA1);
        out.push(data.len() as u8);
    } else {
        out.push(OP_PUSHDATA2);
        out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    }
    out.extend_from_slice(data);
    Ok(())
}

/// Parsed fields of a canonical two-branch PQ CLTV redeem script.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParsedPqTimelockRedeemScript {
    pub immediate_commit: Hash256,
    pub immediate_pubkey: [u8; 33],
    pub locktime: u32,
    pub delayed_commit: Hash256,
    pub delayed_pubkey: [u8; 33],
}

impl ParsedPqTimelockRedeemScript {
    pub fn locktime_kind(&self) -> LocktimeKind {
        LocktimeKind::from_locktime(self.locktime)
    }
}

/// Builds the canonical 146..=151-byte two-branch PQ CLTV redeem script:
/// ```text
/// OP_IF
///   OP_SHA256 <32B immediate_commit> OP_EQUALVERIFY <33B immediate_pubkey> OP_CHECKSIG
/// OP_ELSE
///   <locktime> OP_CHECKLOCKTIMEVERIFY OP_DROP
///   OP_SHA256 <32B delayed_commit> OP_EQUALVERIFY <33B delayed_pubkey> OP_CHECKSIG
/// OP_ENDIF
/// ```
pub fn build_pq_timelock_redeem_script(
    immediate_commit: &Hash256,
    immediate_pubkey: &[u8; 33],
    locktime: u32,
    delayed_commit: &Hash256,
    delayed_pubkey: &[u8; 33],
) -> Result<Vec<u8>, String> {
    if locktime == 0 {
        return Err("locktime must be >= 1".to_string());
    }
    PublicKey::from_slice(immediate_pubkey)
        .map_err(|_| "invalid compressed secp256k1 pubkey for immediate branch".to_string())?;
    PublicKey::from_slice(delayed_pubkey)
        .map_err(|_| "invalid compressed secp256k1 pubkey for delayed branch".to_string())?;
    if immediate_pubkey == delayed_pubkey {
        return Err("immediate and delayed branches must use distinct public keys".to_string());
    }
    if immediate_commit == delayed_commit {
        return Err(
            "immediate and delayed branches must use distinct SHA-256 preimage commitments"
                .to_string(),
        );
    }

    let mut script = Vec::with_capacity(PQ_TIMELOCK_MAX_REDEEM_LEN);
    script.push(OP_IF);
    script.push(OP_SHA256);
    script.push(0x20);
    script.extend_from_slice(immediate_commit);
    script.push(OP_EQUALVERIFY);
    script.push(0x21);
    script.extend_from_slice(immediate_pubkey);
    script.push(OP_CHECKSIG);

    script.push(OP_ELSE);
    push_script_num(&mut script, i64::from(locktime));
    script.push(OP_CHECKLOCKTIMEVERIFY);
    script.push(OP_DROP);
    script.push(OP_SHA256);
    script.push(0x20);
    script.extend_from_slice(delayed_commit);
    script.push(OP_EQUALVERIFY);
    script.push(0x21);
    script.extend_from_slice(delayed_pubkey);
    script.push(OP_CHECKSIG);
    script.push(OP_ENDIF);

    debug_assert!((PQ_TIMELOCK_MIN_REDEEM_LEN..=PQ_TIMELOCK_MAX_REDEEM_LEN).contains(&script.len()));
    debug_assert!(script.len() <= MAX_SCRIPT_ELEMENT_SIZE);
    debug_assert_eq!(script_sigop_count(&script, true), PQ_TIMELOCK_SIGOPS);
    Ok(script)
}

/// Parses a canonical PQ CLTV redeem script back into its exact branch commitments,
/// compressed public keys, and BIP 65 locktime.
pub fn parse_pq_timelock_redeem_script(script: &[u8]) -> Option<ParsedPqTimelockRedeemScript> {
    if !(PQ_TIMELOCK_MIN_REDEEM_LEN..=PQ_TIMELOCK_MAX_REDEEM_LEN).contains(&script.len()) {
        return None;
    }
    if script[0] != OP_IF {
        return None;
    }
    let (immediate_commit, immediate_pubkey) =
        parse_pq_vault_redeem_script(&script[1..1 + PQ_VAULT_REDEEM_SCRIPT_LEN])?;
    let else_pos = 1 + PQ_VAULT_REDEEM_SCRIPT_LEN;
    if script[else_pos] != OP_ELSE {
        return None;
    }
    let mut pc = else_pos + 1;
    let locktime_i64 = read_minimal_script_num(script, &mut pc)?;
    if locktime_i64 < 1 || locktime_i64 > i64::from(u32::MAX) {
        return None;
    }
    let locktime = locktime_i64 as u32;
    let expected_end = pc + 2 + PQ_VAULT_REDEEM_SCRIPT_LEN + 1;
    if script.len() != expected_end {
        return None;
    }
    if script[pc] != OP_CHECKLOCKTIMEVERIFY || script[pc + 1] != OP_DROP {
        return None;
    }
    let delayed_start = pc + 2;
    let (delayed_commit, delayed_pubkey) = parse_pq_vault_redeem_script(
        &script[delayed_start..delayed_start + PQ_VAULT_REDEEM_SCRIPT_LEN],
    )?;
    if script[delayed_start + PQ_VAULT_REDEEM_SCRIPT_LEN] != OP_ENDIF {
        return None;
    }
    if immediate_pubkey == delayed_pubkey || immediate_commit == delayed_commit {
        return None;
    }
    Some(ParsedPqTimelockRedeemScript {
        immediate_commit,
        immediate_pubkey,
        locktime,
        delayed_commit,
        delayed_pubkey,
    })
}

/// Vault Type 1 — PQ Dead-Man's Switch / Inheritance Vault (`OP_CHECKLOCKTIMEVERIFY`).
pub struct PqInheritanceVaultSpec {
    pub address: String,
    pub script_pubkey: Vec<u8>,
    pub redeem_script: Vec<u8>,
    pub locktime: u32,
    pub locktime_kind: LocktimeKind,
    pub owner_pubkey: [u8; 33],
    pub owner_commit: Hash256,
    pub owner_preimage: [u8; PQ_VAULT_PREIMAGE_LEN],
    pub heir_pubkey: [u8; 33],
    pub heir_commit: Hash256,
    pub heir_preimage: Option<[u8; PQ_VAULT_PREIMAGE_LEN]>,
}

impl Drop for PqInheritanceVaultSpec {
    fn drop(&mut self) {
        self.owner_preimage.zeroize();
        if let Some(pre) = self.heir_preimage.as_mut() {
            pre.zeroize();
        }
    }
}

/// Offline recovery kit for an inheritance vault heir (mathematically unspendable until `locktime`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HeirRecoveryKit {
    pub version: u32,
    pub vault_address: String,
    pub network: String,
    pub locktime: u32,
    pub locktime_kind: LocktimeKind,
    pub redeem_script_hex: String,
    pub heir_pubkey_hex: String,
    pub heir_commit_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heir_privkey_wif: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heir_preimage_hex: Option<String>,
    pub spend_instructions: String,
}

impl Drop for HeirRecoveryKit {
    fn drop(&mut self) {
        if let Some(wif) = self.heir_privkey_wif.as_mut() {
            wif.zeroize();
        }
        if let Some(pre) = self.heir_preimage_hex.as_mut() {
            pre.zeroize();
        }
    }
}

/// Vault Type 2 — PQ Anti-Theft / Time-Locked Clawback Vault (`OP_CHECKLOCKTIMEVERIFY`).
///
/// Uses consensus-enforced BIP 65 `OP_CHECKLOCKTIMEVERIFY` (`unlock_locktime = creation_height + delay_blocks`)
/// so the hot branch cannot spend before `unlock_locktime`, while the cold emergency branch
/// can claw back funds immediately at any block height.
pub struct PqClawbackVaultSpec {
    pub address: String,
    pub script_pubkey: Vec<u8>,
    pub redeem_script: Vec<u8>,
    pub creation_height: u32,
    pub delay_blocks: u32,
    pub unlock_locktime: u32,
    pub emergency_pubkey: [u8; 33],
    pub emergency_commit: Hash256,
    pub emergency_preimage: Option<[u8; PQ_VAULT_PREIMAGE_LEN]>,
    pub hot_pubkey: [u8; 33],
    pub hot_commit: Hash256,
    pub hot_preimage: [u8; PQ_VAULT_PREIMAGE_LEN],
}

impl Drop for PqClawbackVaultSpec {
    fn drop(&mut self) {
        if let Some(pre) = self.emergency_preimage.as_mut() {
            pre.zeroize();
        }
        self.hot_preimage.zeroize();
    }
}

/// Offline recovery kit for a clawback vault's emergency cold sweep key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EmergencyRecoveryKit {
    pub version: u32,
    pub vault_address: String,
    pub network: String,
    pub creation_height: u32,
    pub delay_blocks: u32,
    pub unlock_locktime: u32,
    pub redeem_script_hex: String,
    pub emergency_pubkey_hex: String,
    pub emergency_commit_hex: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emergency_privkey_wif: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emergency_preimage_hex: Option<String>,
    pub clawback_instructions: String,
}

impl Drop for EmergencyRecoveryKit {
    fn drop(&mut self) {
        if let Some(wif) = self.emergency_privkey_wif.as_mut() {
            wif.zeroize();
        }
        if let Some(pre) = self.emergency_preimage_hex.as_mut() {
            pre.zeroize();
        }
    }
}

/// Generates a fresh CSPRNG secp256k1 secret key and compressed public key.
pub fn generate_fresh_keypair() -> Result<(SecretKey, [u8; 33]), String> {
    let secp = crate::crypto_rng::randomized_secp();
    let sk = crate::crypto_rng::generate_secp256k1_secret()?;
    let pk = PublicKey::from_secret_key(secp, &sk).serialize();
    Ok((sk, pk))
}

/// Generates a fresh CSPRNG 256-bit (32-byte) SHA-256 preimage, failing closed on OS RNG error.
pub fn generate_fresh_preimage() -> Result<zeroize::Zeroizing<[u8; PQ_VAULT_PREIMAGE_LEN]>, String>
{
    crate::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()
}

/// Deterministic constructor for a PQ Inheritance Vault (`OP_CHECKLOCKTIMEVERIFY`).
pub fn build_pq_inheritance_vault_with_secrets(
    owner_pubkey: &[u8; 33],
    owner_preimage: [u8; PQ_VAULT_PREIMAGE_LEN],
    heir_pubkey: &[u8; 33],
    heir_commit: Hash256,
    heir_preimage: Option<[u8; PQ_VAULT_PREIMAGE_LEN]>,
    locktime: u32,
    network: Network,
) -> Result<PqInheritanceVaultSpec, String> {
    if let Some(ref pre) = heir_preimage {
        if sha256(pre) != heir_commit {
            return Err("heir preimage does not match heir commit hash".to_string());
        }
    }
    let owner_commit = sha256(&owner_preimage);
    let redeem_script = build_pq_timelock_redeem_script(
        &owner_commit,
        owner_pubkey,
        locktime,
        &heir_commit,
        heir_pubkey,
    )?;
    let script_pubkey = pq_vault_script_pubkey(&redeem_script);
    let address = script_pubkey_to_address(&script_pubkey, network)
        .ok_or_else(|| "failed to encode PQ inheritance vault P2SH address".to_string())?;
    Ok(PqInheritanceVaultSpec {
        address,
        script_pubkey,
        redeem_script,
        locktime,
        locktime_kind: LocktimeKind::from_locktime(locktime),
        owner_pubkey: *owner_pubkey,
        owner_commit,
        owner_preimage,
        heir_pubkey: *heir_pubkey,
        heir_commit,
        heir_preimage,
    })
}

/// Deterministic constructor for a PQ Anti-Theft Clawback Vault (`OP_CHECKLOCKTIMEVERIFY`).
#[allow(clippy::too_many_arguments)]
pub fn build_pq_clawback_vault_with_secrets(
    emergency_pubkey: &[u8; 33],
    emergency_commit: Hash256,
    emergency_preimage: Option<[u8; PQ_VAULT_PREIMAGE_LEN]>,
    hot_pubkey: &[u8; 33],
    hot_preimage: [u8; PQ_VAULT_PREIMAGE_LEN],
    creation_height: u32,
    delay_blocks: u32,
    network: Network,
) -> Result<PqClawbackVaultSpec, String> {
    if delay_blocks == 0 {
        return Err("delay_blocks must be >= 1".to_string());
    }
    let unlock_locktime = creation_height
        .checked_add(delay_blocks)
        .ok_or_else(|| "creation_height + delay_blocks overflows u32".to_string())?;
    if unlock_locktime >= LOCKTIME_THRESHOLD {
        return Err(format!(
            "computed unlock_locktime ({unlock_locktime}) must stay in block-height domain (< {LOCKTIME_THRESHOLD})"
        ));
    }
    if let Some(ref pre) = emergency_preimage {
        if sha256(pre) != emergency_commit {
            return Err("emergency preimage does not match emergency commit hash".to_string());
        }
    }
    let hot_commit = sha256(&hot_preimage);
    let redeem_script = build_pq_timelock_redeem_script(
        &emergency_commit,
        emergency_pubkey,
        unlock_locktime,
        &hot_commit,
        hot_pubkey,
    )?;
    let script_pubkey = pq_vault_script_pubkey(&redeem_script);
    let address = script_pubkey_to_address(&script_pubkey, network)
        .ok_or_else(|| "failed to encode PQ clawback vault P2SH address".to_string())?;
    Ok(PqClawbackVaultSpec {
        address,
        script_pubkey,
        redeem_script,
        creation_height,
        delay_blocks,
        unlock_locktime,
        emergency_pubkey: *emergency_pubkey,
        emergency_commit,
        emergency_preimage,
        hot_pubkey: *hot_pubkey,
        hot_commit,
        hot_preimage,
    })
}

/// One-time offline recovery backup for the owner (inheritance) or hot (clawback) branch.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BranchRecoveryBackup {
    pub version: u32,
    pub vault_address: String,
    pub network: String,
    pub branch: String,
    pub locktime: u32,
    pub locktime_kind: LocktimeKind,
    pub redeem_script_hex: String,
    pub pubkey_hex: String,
    pub commit_hex: String,
    pub wif: String,
    pub preimage_hex: String,
    pub warning: String,
}

impl Drop for BranchRecoveryBackup {
    fn drop(&mut self) {
        self.wif.zeroize();
        self.preimage_hex.zeroize();
    }
}

/// Builds a one-time offline recovery backup for an inheritance vault's owner branch.
pub fn build_owner_recovery_backup(
    spec: &PqInheritanceVaultSpec,
    owner_wif: String,
    network: Network,
) -> BranchRecoveryBackup {
    BranchRecoveryBackup {
        version: 1,
        vault_address: spec.address.clone(),
        network: network_name(network).to_string(),
        branch: TimelockSpendBranch::Owner.as_str().to_string(),
        locktime: spec.locktime,
        locktime_kind: spec.locktime_kind,
        redeem_script_hex: hex_encode(&spec.redeem_script),
        pubkey_hex: hex_encode(&spec.owner_pubkey),
        commit_hex: hex_encode(&spec.owner_commit),
        wif: owner_wif,
        preimage_hex: hex_encode(&spec.owner_preimage),
        warning: "One-time owner branch backup. Store offline in an encrypted backup; this WIF, preimage, and redeemScript can spend the vault immediately on any synced node even if local wallet files are lost.".to_string(),
    }
}

/// Builds a one-time offline recovery backup for a clawback vault's hot branch.
pub fn build_hot_recovery_backup(
    spec: &PqClawbackVaultSpec,
    hot_wif: String,
    network: Network,
) -> BranchRecoveryBackup {
    BranchRecoveryBackup {
        version: 1,
        vault_address: spec.address.clone(),
        network: network_name(network).to_string(),
        branch: TimelockSpendBranch::HotDelayed.as_str().to_string(),
        locktime: spec.unlock_locktime,
        locktime_kind: LocktimeKind::BlockHeight,
        redeem_script_hex: hex_encode(&spec.redeem_script),
        pubkey_hex: hex_encode(&spec.hot_pubkey),
        commit_hex: hex_encode(&spec.hot_commit),
        wif: hot_wif,
        preimage_hex: hex_encode(&spec.hot_preimage),
        warning: format!(
            "One-time hot branch backup. Store separately from the emergency cold kit; this WIF, preimage, and redeemScript can spend the vault after block {} on any synced node.",
            spec.unlock_locktime
        ),
    }
}

/// Returns `true` when the vault's BIP 65 timelock has been reached or passed.
pub fn is_timelock_expired(
    locktime: u32,
    locktime_kind: LocktimeKind,
    current_height: u32,
    current_time: u64,
) -> bool {
    match locktime_kind {
        LocktimeKind::BlockHeight => current_height >= locktime,
        LocktimeKind::UnixTimestamp => current_time >= u64::from(locktime),
    }
}

/// Returns an operator warning for an unspent vault whose timelock has expired/unlocked.
pub fn expired_vault_warning(
    vault: &PqTimelockVaultRecord,
    current_height: u32,
    current_time: u64,
) -> Option<String> {
    expired_vault_warning_with_balance(vault, current_height, current_time, None)
}

/// Returns an operator warning for an expired/unlocked timelock vault, keeping the alarm active
/// whenever `confirmed_balance_zat` is `Some(bal)` with `bal > 0` even if a spend was broadcast
/// or previously marked spent.
pub fn expired_vault_warning_with_balance(
    vault: &PqTimelockVaultRecord,
    current_height: u32,
    current_time: u64,
    confirmed_balance_zat: Option<i64>,
) -> Option<String> {
    let has_confirmed_funds = confirmed_balance_zat.is_some_and(|bal| bal > 0);
    if !has_confirmed_funds && vault.spent_txid.is_some() {
        return None;
    }
    if !is_timelock_expired(
        vault.locktime,
        vault.locktime_kind,
        current_height,
        current_time,
    ) {
        return None;
    }
    match vault.kind {
        PqTimelockVaultKind::Clawback => Some(format!(
            "Clawback vault {} timelock expired at block {} (current height {}). Hot branch is now unlocked and anti-theft delay no longer applies; DO NOT deposit new funds into this address and move existing funds to a fresh vault before relying on clawback protection.",
            vault.address, vault.locktime, current_height
        )),
        PqTimelockVaultKind::Inheritance => Some(format!(
            "Inheritance vault {} timelock ({}) has expired/unlocked. The heir branch can now spend immediately; roll funds to a fresh inheritance vault if you are still active.",
            vault.address, vault.locktime
        )),
    }
}

/// Builds a self-contained offline Heir Recovery Kit for an inheritance vault.
pub fn build_heir_recovery_kit(
    spec: &PqInheritanceVaultSpec,
    heir_privkey_wif: Option<String>,
    network: Network,
) -> HeirRecoveryKit {
    let lock_desc = match spec.locktime_kind {
        LocktimeKind::BlockHeight => format!("block height {}", spec.locktime),
        LocktimeKind::UnixTimestamp => format!("UNIX timestamp {}", spec.locktime),
    };
    HeirRecoveryKit {
        version: 1,
        vault_address: spec.address.clone(),
        network: network_name(network).to_string(),
        locktime: spec.locktime,
        locktime_kind: spec.locktime_kind,
        redeem_script_hex: hex_encode(&spec.redeem_script),
        heir_pubkey_hex: hex_encode(&spec.heir_pubkey),
        heir_commit_hex: hex_encode(&spec.heir_commit),
        heir_privkey_wif,
        heir_preimage_hex: spec.heir_preimage.as_ref().map(|p| hex_encode(p)),
        spend_instructions: format!(
            "Unspendable by the heir until {lock_desc} (BIP 65 OP_CHECKLOCKTIMEVERIFY). Once reached, store the WIF and preimage in 0600 files (never pass secrets on CLI argv) and sweep on any synced node with: fluxd-rust pq timelock-spend {} heir <destination_address> --privkey-file <heir.wif> --preimage-file <heir.preimage> --redeem-script <redeem_script_hex> (or register first via importpqtimelockvault).",
            spec.address
        ),
    }
}

/// Builds a self-contained offline Emergency Recovery Kit for a clawback vault.
pub fn build_emergency_recovery_kit(
    spec: &PqClawbackVaultSpec,
    emergency_privkey_wif: Option<String>,
    network: Network,
) -> EmergencyRecoveryKit {
    EmergencyRecoveryKit {
        version: 1,
        vault_address: spec.address.clone(),
        network: network_name(network).to_string(),
        creation_height: spec.creation_height,
        delay_blocks: spec.delay_blocks,
        unlock_locktime: spec.unlock_locktime,
        redeem_script_hex: hex_encode(&spec.redeem_script),
        emergency_pubkey_hex: hex_encode(&spec.emergency_pubkey),
        emergency_commit_hex: hex_encode(&spec.emergency_commit),
        emergency_privkey_wif,
        emergency_preimage_hex: spec.emergency_preimage.as_ref().map(|p| hex_encode(p)),
        clawback_instructions: format!(
            "Cold emergency clawback key is NOT persisted on the hot node and can sweep {} IMMEDIATELY at any block height. Hot branch is consensus-locked until block {}; anti-theft protection ends at expiry (sweep before block {} and never deposit new funds after expiry). Store the WIF and preimage in offline 0600 files (never pass secrets on CLI argv) and sweep on any synced node with: fluxd-rust pq timelock-spend {} emergency <safe_pq_address> --privkey-file <emergency.wif> --preimage-file <emergency.preimage> --redeem-script <redeem_script_hex> (or register first via importpqtimelockvault).",
            spec.address, spec.unlock_locktime, spec.unlock_locktime, spec.address
        ),
    }
}

fn network_name(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet",
        Network::Regtest => "regtest",
    }
}

/// Encodes a `SecretKey` into compressed WIF while zeroizing its raw 32-byte buffer.
pub fn encode_secret_key_wif(sk: &SecretKey, network: Network) -> String {
    let mut raw = sk.secret_bytes();
    let wif = secret_key_to_wif(&raw, network, true);
    raw.zeroize();
    wif
}

/// Decodes a WIF string into a `SecretKey` while zeroizing the intermediate 32-byte buffer.
pub fn decode_secret_key_wif(wif: &str, network: Network) -> Result<SecretKey, String> {
    let (mut raw, compressed) = wif_to_secret_key(wif.trim(), network)
        .map_err(|_| "invalid WIF private key".to_string())?;
    if !compressed {
        raw.zeroize();
        return Err("PQ timelock vaults require compressed WIF private keys".to_string());
    }
    let res = SecretKey::from_slice(&raw)
        .map_err(|_| "WIF decoded to invalid secp256k1 secret key".to_string());
    raw.zeroize();
    res
}

/// Low-level input signer that builds the exact push-only `scriptSig` using the
/// transaction's current `tx.lock_time` and `tx.vin[input_index].sequence` without
/// modifying them or running `verify_script`. Useful for negative consensus VM tests
/// that assert `OP_CHECKLOCKTIMEVERIFY` rejects premature `nLockTime` or final `nSequence`.
#[allow(clippy::too_many_arguments)]
pub fn sign_pq_timelock_input_raw(
    tx: &mut Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    branch: TimelockSpendBranch,
    secret_key: &SecretKey,
    preimage: &[u8; PQ_VAULT_PREIMAGE_LEN],
    redeem_script: &[u8],
) -> Result<(), String> {
    if input_index >= tx.vin.len() {
        return Err("input index out of range".to_string());
    }
    let parsed = parse_pq_timelock_redeem_script(redeem_script)
        .ok_or_else(|| "redeem script is not a canonical PQ timelock vault".to_string())?;

    let (expected_commit, expected_pubkey, branch_op) = if branch.is_immediate() {
        (parsed.immediate_commit, parsed.immediate_pubkey, OP_1)
    } else {
        (parsed.delayed_commit, parsed.delayed_pubkey, OP_0)
    };

    if sha256(preimage) != expected_commit {
        return Err(
            "PQ timelock preimage does not match commit hash for selected branch".to_string(),
        );
    }
    let secp = crate::crypto_rng::randomized_secp();
    let derived_pubkey = PublicKey::from_secret_key(secp, secret_key).serialize();
    if derived_pubkey != expected_pubkey {
        return Err("signing key does not match pubkey for selected branch".to_string());
    }

    let sighash = signature_hash(
        tx,
        Some(input_index),
        redeem_script,
        amount,
        SighashType(SIGHASH_ALL),
        consensus_branch_id,
    )
    .map_err(|err| format!("failed to compute PQ timelock sighash: {err}"))?;

    let msg = Message::from_digest(sighash);
    let mut sig = crate::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
    sig.normalize_s();
    let mut sig_bytes = sig.serialize_der().to_vec();
    sig_bytes.push(SIGHASH_ALL as u8);

    let mut script_sig =
        Vec::with_capacity(sig_bytes.len() + PQ_VAULT_PREIMAGE_LEN + redeem_script.len() + 10);
    push_minimal_data(&mut script_sig, &sig_bytes)?;
    push_minimal_data(&mut script_sig, preimage)?;
    script_sig.push(branch_op);
    push_minimal_data(&mut script_sig, redeem_script)?;
    debug_assert!(is_push_only(&script_sig));
    tx.vin[input_index].script_sig = script_sig;
    Ok(())
}

/// Constructs the exact push-only `scriptSig` for `input_index`, sets required BIP 65
/// `tx.lock_time` and `tx.vin[input_index].sequence = 0xfffffffe` for delayed branches,
/// signs with a low-S strict DER signature, AND locally self-verifies the result against
/// `fluxd_script::interpreter::verify_script` with `STANDARD_SCRIPT_VERIFY_FLAGS`.
#[allow(clippy::too_many_arguments)]
pub fn sign_pq_timelock_spend(
    tx: &mut Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    branch: TimelockSpendBranch,
    secret_key: &SecretKey,
    preimage: &[u8; PQ_VAULT_PREIMAGE_LEN],
    redeem_script: &[u8],
) -> Result<(), String> {
    if input_index >= tx.vin.len() {
        return Err("input index out of range".to_string());
    }
    let parsed = parse_pq_timelock_redeem_script(redeem_script)
        .ok_or_else(|| "redeem script is not a canonical PQ timelock vault".to_string())?;

    if branch.is_delayed() {
        if tx.lock_time == 0 {
            tx.lock_time = parsed.locktime;
        } else {
            let same_domain =
                (tx.lock_time < LOCKTIME_THRESHOLD) == (parsed.locktime < LOCKTIME_THRESHOLD);
            if !same_domain {
                return Err(format!(
                    "transaction lock_time ({}) uses a different domain than vault locktime ({})",
                    tx.lock_time, parsed.locktime
                ));
            }
            if tx.lock_time < parsed.locktime {
                tx.lock_time = parsed.locktime;
            }
        }
        if tx.vin[input_index].sequence == u32::MAX {
            tx.vin[input_index].sequence = CLTV_NON_FINAL_SEQUENCE;
        }
    }

    sign_pq_timelock_input_raw(
        tx,
        input_index,
        amount,
        consensus_branch_id,
        branch,
        secret_key,
        preimage,
        redeem_script,
    )?;

    let script_pubkey = pq_vault_script_pubkey(redeem_script);
    verify_script(
        &tx.vin[input_index].script_sig,
        &script_pubkey,
        tx,
        input_index,
        amount,
        STANDARD_SCRIPT_VERIFY_FLAGS,
        consensus_branch_id,
    )
    .map_err(|err| format!("PQ timelock self-verification failed: {err:?}"))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Mempool Vault Spend Alarm (`scan_mempool_for_vault_alerts`)
// ---------------------------------------------------------------------------

/// A vault opening in the mempool or an active block. A known block height
/// alone does not establish that the input spent a tracked output.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PqVaultSpendAlert {
    pub vault_address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub vault_kind: PqTimelockVaultKind,
    pub branch: TimelockSpendBranch,
    pub severity: String,
    pub txid: String,
    pub input_index: usize,
    pub spent_outpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_zat: Option<i64>,
    pub tx_lock_time: u32,
    pub vault_locktime: u32,
    pub fee_zat: i64,
    #[serde(default, rename = "prevoutVerified")]
    pub prevout_verified: bool,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_height: Option<u32>,
    pub message: String,
}

/// Lock-free snapshot of mempool transaction inputs captured before releasing the mempool mutex.
#[derive(Clone, Debug)]
pub struct MempoolVaultInputSnapshot {
    pub input_index: usize,
    pub prevout: OutPoint,
    pub script_sig: Vec<u8>,
    pub mempool_prevout: Option<(Vec<u8>, i64)>,
}

/// Lock-free snapshot of a single mempool transaction for vault spend alarm scanning.
#[derive(Clone, Debug)]
pub struct MempoolVaultTxSnapshot {
    pub txid: Hash256,
    pub lock_time: u32,
    pub fee: i64,
    pub inputs: Vec<MempoolVaultInputSnapshot>,
}

/// Complete mempool snapshot captured under the mempool mutex so chainstate lookups run lock-free.
#[derive(Clone, Debug, Default)]
pub struct MempoolVaultScanSnapshot {
    pub tx_count: usize,
    pub txs: Vec<MempoolVaultTxSnapshot>,
}

/// Captures mempool transaction inputs and in-mempool prevouts so callers can immediately release
/// the mempool mutex before running chainstate UTXO lookups.
pub fn snapshot_mempool_for_vault_alerts(mempool: &Mempool) -> MempoolVaultScanSnapshot {
    let tx_count = mempool.size();
    let mut txs = Vec::with_capacity(tx_count);
    for entry in mempool.entries() {
        let mut inputs = Vec::with_capacity(entry.tx.vin.len());
        for (input_index, txin) in entry.tx.vin.iter().enumerate() {
            let mempool_prevout = mempool
                .prevout(&txin.prevout)
                .map(|p| (p.script_pubkey, p.value));
            inputs.push(MempoolVaultInputSnapshot {
                input_index,
                prevout: txin.prevout.clone(),
                script_sig: txin.script_sig.clone(),
                mempool_prevout,
            });
        }
        txs.push(MempoolVaultTxSnapshot {
            txid: entry.txid,
            lock_time: entry.tx.lock_time,
            fee: entry.fee,
            inputs,
        });
    }
    MempoolVaultScanSnapshot {
        tx_count: mempool.size(),
        txs,
    }
}

/// Builds an alert for an active-chain opening, with or without prevout proof.
#[allow(clippy::too_many_arguments)]
pub fn build_confirmed_vault_spend_alert(
    vault: &PqTimelockVaultRecord,
    txid: &Hash256,
    block_height: u32,
    input_index: usize,
    prevout: &OutPoint,
    value_zat: Option<i64>,
    tx_lock_time: u32,
    branch: TimelockSpendBranch,
) -> PqVaultSpendAlert {
    let txid_hex = display_hash256_hex(txid);
    let (severity, message) = match branch {
        TimelockSpendBranch::HotDelayed => (
            "critical",
            format!(
                "Confirmed hot delayed branch spend detected in block {} for clawback vault {} (tx {}, tx lock_time {}, vault unlock locktime {}).",
                block_height, vault.address, txid_hex, tx_lock_time, vault.locktime
            ),
        ),
        TimelockSpendBranch::Heir => (
            "high",
            format!(
                "Confirmed heir branch spend detected in block {} for inheritance vault {} (tx {}, tx lock_time {}, vault locktime {}).",
                block_height, vault.address, txid_hex, tx_lock_time, vault.locktime
            ),
        ),
        TimelockSpendBranch::Emergency => (
            "info",
            format!(
                "Confirmed emergency cold branch spend detected in block {} for clawback vault {} (tx {}).",
                block_height, vault.address, txid_hex
            ),
        ),
        TimelockSpendBranch::Owner => (
            "info",
            format!(
                "Confirmed owner immediate branch spend detected in block {} for inheritance vault {} (tx {}).",
                block_height, vault.address, txid_hex
            ),
        ),
    };
    let message = if value_zat.is_some() {
        message
    } else {
        format!(
            "Preimage exposed on the {} branch in block {block_height} for vault {} (tx {txid_hex}). Previous output unverified. Do not reuse this vault.",
            branch.as_str(), vault.address
        )
    };
    PqVaultSpendAlert {
        vault_address: vault.address.clone(),
        label: vault.label.clone(),
        vault_kind: vault.kind,
        branch,
        severity: severity.to_string(),
        txid: txid_hex,
        input_index,
        spent_outpoint: format!("{}:{}", display_hash256_hex(&prevout.hash), prevout.index),
        value_zat,
        tx_lock_time,
        vault_locktime: vault.locktime,
        fee_zat: 0,
        prevout_verified: value_zat.is_some(),
        confirmed: value_zat.is_some(),
        block_height: Some(block_height),
        message,
    }
}

fn display_hash256_hex(hash: &Hash256) -> String {
    let mut out = String::with_capacity(64);
    for byte in hash.iter().rev() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn cast_to_bool(data: &[u8]) -> bool {
    for (idx, &byte) in data.iter().enumerate() {
        if byte != 0 {
            return !(idx == data.len() - 1 && byte == 0x80);
        }
    }
    false
}

/// Parses a push-only `scriptSig` into its sequence of pushed stack elements.
fn parse_push_only_items(script_sig: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut items = Vec::new();
    let mut pc = 0usize;
    while pc < script_sig.len() {
        let op = script_sig[pc];
        pc += 1;
        match op {
            OP_0 => items.push(Vec::new()),
            1..=75 => {
                let len = op as usize;
                let data = script_sig.get(pc..pc + len)?;
                pc += len;
                items.push(data.to_vec());
            }
            OP_PUSHDATA1 => {
                let len = *script_sig.get(pc)? as usize;
                pc += 1;
                let data = script_sig.get(pc..pc + len)?;
                pc += len;
                items.push(data.to_vec());
            }
            OP_PUSHDATA2 => {
                let raw_len = script_sig.get(pc..pc + 2)?;
                let len = u16::from_le_bytes([raw_len[0], raw_len[1]]) as usize;
                pc += 2;
                let data = script_sig.get(pc..pc + len)?;
                pc += len;
                items.push(data.to_vec());
            }
            OP_PUSHDATA4 => {
                let raw_len = script_sig.get(pc..pc + 4)?;
                let len =
                    u32::from_le_bytes([raw_len[0], raw_len[1], raw_len[2], raw_len[3]]) as usize;
                pc += 4;
                let data = script_sig.get(pc..pc + len)?;
                pc += len;
                items.push(data.to_vec());
            }
            OP_1NEGATE => items.push(vec![0x81]),
            OP_1..=OP_16 => items.push(vec![op - OP_1 + 1]),
            _ => return None,
        }
    }
    Some(items)
}

/// Infers which branch (`Owner`/`Heir` or `Emergency`/`HotDelayed`) a PQ timelock
/// `scriptSig` is exercising by inspecting the branch selector push item immediately
/// preceding the trailing P2SH `redeemScript`.
pub fn detect_timelock_spend_branch(
    script_sig: &[u8],
    kind: PqTimelockVaultKind,
) -> Option<TimelockSpendBranch> {
    let items = parse_push_only_items(script_sig)?;
    timelock_branch_from_items(&items, kind)
}

pub(crate) fn timelock_branch_from_items(
    items: &[Vec<u8>],
    kind: PqTimelockVaultKind,
) -> Option<TimelockSpendBranch> {
    if items.len() < 4 {
        return None;
    }
    let parsed = parse_pq_timelock_redeem_script(items.last()?)?;
    let immediate = cast_to_bool(&items[items.len() - 2]);
    let commit = if immediate {
        parsed.immediate_commit
    } else {
        parsed.delayed_commit
    };
    if sha256(&items[items.len() - 3]) != commit {
        return None;
    }
    Some(match (kind, immediate) {
        (PqTimelockVaultKind::Inheritance, true) => TimelockSpendBranch::Owner,
        (PqTimelockVaultKind::Inheritance, false) => TimelockSpendBranch::Heir,
        (PqTimelockVaultKind::Clawback, true) => TimelockSpendBranch::Emergency,
        (PqTimelockVaultKind::Clawback, false) => TimelockSpendBranch::HotDelayed,
    })
}

/// Extracts the trailing P2SH `scriptPubKey` implied by a push-only `scriptSig`, if valid.
pub fn p2sh_script_pubkey_from_script_sig(script_sig: &[u8]) -> Option<Vec<u8>> {
    let items = parse_push_only_items(script_sig)?;
    let redeem = items.last()?;
    Some(pq_vault_script_pubkey(redeem))
}

/// Scans a pre-captured mempool snapshot for inputs spending any tracked PQ timelock vault UTXO.
pub fn scan_mempool_snapshot_for_vault_alerts<F>(
    vaults: &[PqTimelockVaultRecord],
    snapshot: &MempoolVaultScanSnapshot,
    lookup_prevout: F,
) -> Vec<PqVaultSpendAlert>
where
    F: Fn(&OutPoint) -> Option<(Vec<u8>, i64)>,
{
    if vaults.is_empty() {
        return Vec::new();
    }
    let mut spk_to_vault: HashMap<Vec<u8>, &PqTimelockVaultRecord> =
        HashMap::with_capacity(vaults.len());
    for rec in vaults {
        if let Ok(redeem) = hex_decode(&rec.redeem_script_hex) {
            let spk = pq_vault_script_pubkey(&redeem);
            spk_to_vault.insert(spk, rec);
        }
    }
    if spk_to_vault.is_empty() {
        return Vec::new();
    }

    let mut alerts = Vec::new();
    for entry in &snapshot.txs {
        let txid_hex = display_hash256_hex(&entry.txid);
        for input in &entry.inputs {
            let prevout_info = input
                .mempool_prevout
                .clone()
                .or_else(|| lookup_prevout(&input.prevout));

            let Some(items) = parse_push_only_items(&input.script_sig) else {
                continue;
            };
            let Some(redeem) = items.last() else {
                continue;
            };
            let script = pq_vault_script_pubkey(redeem);
            if prevout_info.as_ref().is_some_and(|(spk, _)| *spk != script) {
                continue;
            }
            let Some(vault) = spk_to_vault.get(&script) else {
                continue;
            };
            let Some(branch) = timelock_branch_from_items(&items, vault.kind) else {
                continue;
            };

            let (severity, message) = match branch {
                TimelockSpendBranch::HotDelayed => (
                    "critical",
                    format!(
                        "Hot delayed branch spend detected in mempool for clawback vault {} (unlock locktime {} is already unlocked; tx lock_time {}). Flux mempool rejects conflicting spends, so an emergency transaction cannot replace an in-flight mempool spend. Clawback theft protection requires keeping the emergency key offline and sweeping before unlock locktime {} (or moving funds out before expiry); never deposit new funds into an expired clawback vault.",
                        vault.address, vault.locktime, entry.lock_time, vault.locktime
                    ),
                ),
                TimelockSpendBranch::Heir => (
                    "high",
                    format!(
                        "Heir branch spend detected in mempool for inheritance vault {} (locktime {} is already unlocked; tx lock_time {}). Flux mempool rejects conflicting spends, so an owner transaction cannot replace an already-broadcast mempool spend. Inheritance rollover must be completed with the owner branch before locktime {} expires.",
                        vault.address, vault.locktime, entry.lock_time, vault.locktime
                    ),
                ),
                TimelockSpendBranch::Emergency => (
                    "info",
                    format!(
                        "Emergency cold branch spend detected in mempool for clawback vault {} (vault unlock locktime {}).",
                        vault.address, vault.locktime
                    ),
                ),
                TimelockSpendBranch::Owner => (
                    "info",
                    format!(
                        "Owner immediate branch spend detected in mempool for inheritance vault {} (vault locktime {}).",
                        vault.address, vault.locktime
                    ),
                ),
            };

            alerts.push(PqVaultSpendAlert {
                vault_address: vault.address.clone(),
                label: vault.label.clone(),
                vault_kind: vault.kind,
                branch,
                severity: severity.to_string(),
                txid: txid_hex.clone(),
                input_index: input.input_index,
                spent_outpoint: format!(
                    "{}:{}",
                    display_hash256_hex(&input.prevout.hash),
                    input.prevout.index
                ),
                prevout_verified: prevout_info.is_some(),
                value_zat: prevout_info.map(|(_, v)| v),
                tx_lock_time: entry.lock_time,
                vault_locktime: vault.locktime,
                fee_zat: entry.fee,
                confirmed: false,
                block_height: None,
                message,
            });
        }
    }
    alerts.sort_by(|a, b| {
        a.vault_address
            .cmp(&b.vault_address)
            .then_with(|| a.txid.cmp(&b.txid))
            .then_with(|| a.input_index.cmp(&b.input_index))
    });
    alerts
}

/// Scans every transaction in `mempool` for inputs spending any tracked PQ timelock vault
/// UTXO and reports which branch (`Owner`/`Heir` or `Emergency`/`HotDelayed`) is being exercised.
///
/// `lookup_prevout` optionally resolves confirmed UTXO `(script_pubkey, value_zat)` for
/// outpoints not created inside the mempool itself; even when a prevout is unavailable,
/// the scanner still detects tracked vaults from the P2SH `redeemScript` in `scriptSig`.
pub fn scan_mempool_for_vault_alerts<F>(
    vaults: &[PqTimelockVaultRecord],
    mempool: &Mempool,
    lookup_prevout: F,
) -> Vec<PqVaultSpendAlert>
where
    F: Fn(&OutPoint) -> Option<(Vec<u8>, i64)>,
{
    let snapshot = snapshot_mempool_for_vault_alerts(mempool);
    scan_mempool_snapshot_for_vault_alerts(vaults, &snapshot, lookup_prevout)
}

// ---------------------------------------------------------------------------
// Persistent Encrypted Store (`pq_timelock_vaults.json`)
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
pub struct PqTimelockVaultRecord {
    pub kind: PqTimelockVaultKind,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub redeem_script_hex: String,
    pub locktime: u32,
    pub locktime_kind: LocktimeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_blocks: Option<u32>,
    /// Immediate branch (`OP_1`): Owner for Inheritance, Emergency for Clawback.
    pub immediate_pubkey_hex: String,
    pub immediate_commit_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immediate_privkey_wif: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immediate_preimage_hex: Option<String>,
    /// Delayed branch (`OP_0`): Heir for Inheritance, Hot for Clawback.
    pub delayed_pubkey_hex: String,
    pub delayed_commit_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delayed_privkey_wif: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delayed_preimage_hex: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_txid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spent_branch: Option<TimelockSpendBranch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_spend_txid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_spend_branch: Option<TimelockSpendBranch>,
}

impl std::fmt::Debug for PqTimelockVaultRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqTimelockVaultRecord")
            .field("kind", &self.kind)
            .field("address", &self.address)
            .field("label", &self.label)
            .field("locktime", &self.locktime)
            .field("locktime_kind", &self.locktime_kind)
            .field("created_at", &self.created_at)
            .field("archived", &self.archived)
            .field("spent_txid", &self.spent_txid)
            .field("pending_spend_txid", &self.pending_spend_txid)
            .field("secrets", &"<redacted>")
            .finish()
    }
}

impl Drop for PqTimelockVaultRecord {
    fn drop(&mut self) {
        if let Some(s) = self.immediate_privkey_wif.as_mut() {
            s.zeroize();
        }
        if let Some(s) = self.immediate_preimage_hex.as_mut() {
            s.zeroize();
        }
        if let Some(s) = self.delayed_privkey_wif.as_mut() {
            s.zeroize();
        }
        if let Some(s) = self.delayed_preimage_hex.as_mut() {
            s.zeroize();
        }
    }
}

impl PqTimelockVaultRecord {
    fn secret_fields(&self) -> [&Option<String>; 4] {
        [
            &self.immediate_privkey_wif,
            &self.immediate_preimage_hex,
            &self.delayed_privkey_wif,
            &self.delayed_preimage_hex,
        ]
    }

    fn secret_fields_mut(&mut self) -> [&mut Option<String>; 4] {
        [
            &mut self.immediate_privkey_wif,
            &mut self.immediate_preimage_hex,
            &mut self.delayed_privkey_wif,
            &mut self.delayed_preimage_hex,
        ]
    }

    pub fn is_sealed(&self) -> bool {
        self.secret_fields()
            .into_iter()
            .flatten()
            .any(|s| s.starts_with("enc:v1:"))
    }

    pub fn has_unsealed_secrets(&self) -> bool {
        self.secret_fields()
            .into_iter()
            .flatten()
            .any(|s| !s.is_empty() && !s.starts_with("enc:v1:"))
    }
}

fn default_timelock_store_version() -> u32 {
    1
}

const PQ_TIMELOCK_MAC_DOMAIN: &[u8] = b"fluxd-pq-timelock-mac-v1";

/// Persistent store for Inheritance & Clawback Time-Locked Vaults
/// (`<data-dir>/pq_timelock_vaults.json`).
///
/// Locking invariant: always serialize read-modify-write operations under
/// `crate::pq_vault::pq_vault_lock()` before acquiring `ssp_vault_lock` or the
/// wallet mutex (`pq_vault_lock -> ssp_vault_lock -> wallet`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqTimelockVaultStore {
    #[serde(default = "default_timelock_store_version")]
    pub version: u32,
    #[serde(default)]
    pub vaults: Vec<PqTimelockVaultRecord>,
    /// Mutable spend evidence is kept separate from the authenticated keys.
    #[serde(
        default,
        skip_serializing_if = "crate::pq_vault::VaultSpends::is_empty"
    )]
    pub(crate) spends: crate::pq_vault::VaultSpends,
    /// DEK-derived HMAC-SHA256 tag authenticating the sealed timelock vault store against
    /// tampering or plaintext downgrade attacks (M1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_mac_hex: Option<String>,
}

impl Default for PqTimelockVaultStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PqTimelockVaultStore {
    pub fn new() -> Self {
        Self {
            version: default_timelock_store_version(),
            vaults: Vec::new(),
            spends: crate::pq_vault::VaultSpends::new(),
            integrity_mac_hex: None,
        }
    }

    fn canonical_mac_payload(&self) -> Result<Vec<u8>, String> {
        /// Canonical MAC projection excluding mutable spend bookkeeping fields
        /// (`archived`, `spent_txid`, `spent_branch`, `pending_spend_txid`,
        /// `pending_spend_branch`) that may be updated while the wallet is locked (H2).
        #[derive(Serialize)]
        struct RecordMacView<'a> {
            kind: PqTimelockVaultKind,
            address: &'a str,
            label: &'a Option<String>,
            redeem_script_hex: &'a str,
            locktime: u32,
            locktime_kind: LocktimeKind,
            creation_height: Option<u32>,
            delay_blocks: Option<u32>,
            immediate_pubkey_hex: &'a str,
            immediate_commit_hex: &'a str,
            immediate_privkey_wif: &'a Option<String>,
            immediate_preimage_hex: &'a Option<String>,
            delayed_pubkey_hex: &'a str,
            delayed_commit_hex: &'a str,
            delayed_privkey_wif: &'a Option<String>,
            delayed_preimage_hex: &'a Option<String>,
            created_at: u64,
        }
        #[derive(Serialize)]
        struct MacView<'a> {
            version: u32,
            vaults: Vec<RecordMacView<'a>>,
        }
        let vaults = self
            .vaults
            .iter()
            .map(|v| RecordMacView {
                kind: v.kind,
                address: &v.address,
                label: &v.label,
                redeem_script_hex: &v.redeem_script_hex,
                locktime: v.locktime,
                locktime_kind: v.locktime_kind,
                creation_height: v.creation_height,
                delay_blocks: v.delay_blocks,
                immediate_pubkey_hex: &v.immediate_pubkey_hex,
                immediate_commit_hex: &v.immediate_commit_hex,
                immediate_privkey_wif: &v.immediate_privkey_wif,
                immediate_preimage_hex: &v.immediate_preimage_hex,
                delayed_pubkey_hex: &v.delayed_pubkey_hex,
                delayed_commit_hex: &v.delayed_commit_hex,
                delayed_privkey_wif: &v.delayed_privkey_wif,
                delayed_preimage_hex: &v.delayed_preimage_hex,
                created_at: v.created_at,
            })
            .collect();
        serde_json::to_vec(&MacView {
            version: self.version,
            vaults,
        })
        .map_err(|e| format!("failed to serialize pq timelock MAC payload: {e}"))
    }

    fn verify_integrity_mac_bytes(
        &self,
        expected_mac: [u8; 32],
        require_mac: bool,
    ) -> Result<(), String> {
        let Some(mac_hex) = self.integrity_mac_hex.as_deref() else {
            if require_mac {
                return Err(
                    "pq_timelock_vaults.json is missing its integrity MAC while wallet is sealed; possible tampering or downgrade"
                        .to_string(),
                );
            }
            return Ok(());
        };
        let raw = crate::ssp::hex_decode(mac_hex)
            .map_err(|_| "pq_timelock_vaults.json has malformed integrity_mac_hex".to_string())?;
        let actual: [u8; 32] = raw.try_into().map_err(|_| {
            "pq_timelock_vaults.json integrity_mac_hex has invalid length".to_string()
        })?;
        if !crate::hd_wallet::ct_eq_32(&actual, &expected_mac) {
            return Err(
                "pq_timelock_vaults.json failed integrity MAC verification; possible tampering or corruption"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn path_for(data_dir: &Path) -> PathBuf {
        data_dir.join(PQ_TIMELOCK_VAULTS_FILE_NAME)
    }

    pub fn load(data_dir: &Path) -> Result<Option<Self>, String> {
        Self::load_from_path(&Self::path_for(data_dir))
    }

    pub fn load_from_path(path: &Path) -> Result<Option<Self>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = zeroize::Zeroizing::new(
            fs::read_to_string(path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?,
        );
        let state: Self =
            serde_json::from_str(&raw).map_err(|e| format!("invalid {}: {e}", path.display()))?;
        Ok(Some(state))
    }

    pub fn is_sealed(&self) -> bool {
        self.vaults.iter().any(PqTimelockVaultRecord::is_sealed)
    }

    pub fn has_unsealed_secrets(&self) -> bool {
        self.vaults
            .iter()
            .any(PqTimelockVaultRecord::has_unsealed_secrets)
    }

    pub fn seal_secrets_with_key(
        &mut self,
        network: Network,
        key: &[u8; 32],
    ) -> Result<(), String> {
        for vault in &mut self.vaults {
            for field in vault.secret_fields_mut() {
                if let Some(secret) = field.as_mut() {
                    if !secret.is_empty() && !secret.starts_with("enc:v1:") {
                        let ct = Wallet::seal_secret_with_key(
                            network,
                            key,
                            PQ_TIMELOCK_SEAL_AAD,
                            secret.as_bytes(),
                        )
                        .map_err(|e| e.to_string())?;
                        secret.zeroize();
                        *secret = ct;
                    }
                }
            }
        }
        let payload = self.canonical_mac_payload()?;
        let mac =
            Wallet::compute_sidecar_mac_with_key(network, key, PQ_TIMELOCK_MAC_DOMAIN, &payload);
        self.integrity_mac_hex = Some(crate::ssp::hex_encode(&mac));
        Ok(())
    }

    pub fn unseal_secrets_with_key(
        &mut self,
        network: Network,
        key: &[u8; 32],
    ) -> Result<(), String> {
        if self.integrity_mac_hex.is_some() {
            let payload = self.canonical_mac_payload()?;
            let expected = Wallet::compute_sidecar_mac_with_key(
                network,
                key,
                PQ_TIMELOCK_MAC_DOMAIN,
                &payload,
            );
            self.verify_integrity_mac_bytes(expected, false)?;
        }
        for vault in &mut self.vaults {
            for field in vault.secret_fields_mut() {
                if let Some(secret) = field.as_mut() {
                    if secret.starts_with("enc:v1:") {
                        let pt = Wallet::unseal_secret_with_key(
                            network,
                            key,
                            PQ_TIMELOCK_SEAL_AAD,
                            secret,
                        )
                        .map_err(|e| e.to_string())?;
                        *secret = String::from_utf8(pt).map_err(|err| {
                            err.into_bytes().zeroize();
                            "invalid utf8 in sealed pq timelock secret".to_string()
                        })?;
                    }
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn verify_integrity_mac_with_wallet(&self, wallet: &Wallet) -> Result<(), String> {
        let payload = self.canonical_mac_payload()?;
        let expected = wallet
            .compute_sidecar_mac(PQ_TIMELOCK_MAC_DOMAIN, &payload)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "wallet is locked".to_string())?;
        self.verify_integrity_mac_bytes(expected, true)
    }

    pub fn unseal_with_wallet(&mut self, wallet: &Wallet) -> Result<(), String> {
        if wallet.is_encrypted() {
            if wallet.sidecars_sealed() && self.has_unsealed_secrets() {
                return Err(
                    "pq_timelock_vaults.json contains unsealed plaintext secrets while wallet is sealed; possible downgrade or tampering"
                        .to_string(),
                );
            }
            if self.integrity_mac_hex.is_some() || wallet.sidecars_sealed() {
                let payload = self.canonical_mac_payload()?;
                let expected = wallet
                    .compute_sidecar_mac(PQ_TIMELOCK_MAC_DOMAIN, &payload)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "wallet is locked".to_string())?;
                self.verify_integrity_mac_bytes(expected, wallet.sidecars_sealed())?;
            }
        }
        if !self.is_sealed() {
            self.integrity_mac_hex = None;
            return Ok(());
        }
        for vault in &mut self.vaults {
            for field in vault.secret_fields_mut() {
                if let Some(secret) = field.as_mut() {
                    if secret.starts_with("enc:v1:") {
                        let pt = wallet
                            .unseal_external_secret(PQ_TIMELOCK_SEAL_AAD, secret)
                            .map_err(|e| e.to_string())?;
                        *secret = String::from_utf8(pt).map_err(|err| {
                            err.into_bytes().zeroize();
                            "invalid utf8 in sealed pq timelock secret".to_string()
                        })?;
                    }
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn load_or_create_with_wallet(data_dir: &Path, wallet: &Wallet) -> Result<Self, String> {
        if let Some(mut existing) = Self::load(data_dir)? {
            existing.unseal_with_wallet(wallet)?;
            return Ok(existing);
        }
        if wallet.is_encrypted() {
            wallet.require_unlocked_ref().map_err(|e| e.to_string())?;
        }
        Ok(Self::new())
    }

    pub fn save_with_wallet(&self, data_dir: &Path, wallet: &Wallet) -> Result<(), String> {
        if !wallet.is_encrypted() {
            return self.save(data_dir);
        }
        let mut sealed = self.clone();
        for vault in &mut sealed.vaults {
            for field in vault.secret_fields_mut() {
                if let Some(secret) = field.as_mut() {
                    if !secret.is_empty() && !secret.starts_with("enc:v1:") {
                        if let Some(ct) = wallet
                            .seal_external_secret(PQ_TIMELOCK_SEAL_AAD, secret.as_bytes())
                            .map_err(|e| e.to_string())?
                        {
                            secret.zeroize();
                            *secret = ct;
                        }
                    }
                }
            }
        }
        let payload = sealed.canonical_mac_payload()?;
        if let Some(mac) = wallet
            .compute_sidecar_mac(PQ_TIMELOCK_MAC_DOMAIN, &payload)
            .map_err(|e| e.to_string())?
        {
            sealed.integrity_mac_hex = Some(crate::ssp::hex_encode(&mac));
        }
        sealed.save(data_dir)
    }

    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        fs::create_dir_all(data_dir)
            .map_err(|e| format!("failed to create {}: {e}", data_dir.display()))?;
        let path = Self::path_for(data_dir);
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize pq timelock vaults: {e}"))?;
        crate::wallet::write_private_file_atomic(&path, json.as_bytes())
            .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
        Ok(())
    }
}

/// Stages an encrypted copy of `pq_timelock_vaults.json` for atomic commit during `encryptwallet`.
pub fn stage_encrypt_pq_timelock_unlocked(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
) -> Result<Option<StagedPrivateFile>, String> {
    let Some(mut store) = PqTimelockVaultStore::load(data_dir)? else {
        return Ok(None);
    };
    store.seal_secrets_with_key(network, key)?;
    let json = serde_json::to_string_pretty(&store)
        .map_err(|e| format!("failed to serialize pq timelock vaults: {e}"))?;
    let path = PqTimelockVaultStore::path_for(data_dir);
    let staged = StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

/// Stages a re-encrypted copy of `pq_timelock_vaults.json` for atomic commit during `walletpassphrasechange`.
pub fn stage_reencrypt_pq_timelock_unlocked(
    data_dir: &Path,
    network: Network,
    old_key: &[u8; 32],
    new_key: &[u8; 32],
    require_sealed: bool,
) -> Result<Option<StagedPrivateFile>, String> {
    let Some(mut store) = PqTimelockVaultStore::load(data_dir)? else {
        return Ok(None);
    };
    if require_sealed && (store.has_unsealed_secrets() || store.integrity_mac_hex.is_none()) {
        return Err(
            "pq_timelock_vaults.json is unsealed or missing integrity MAC while wallet sidecars are sealed; refusing to re-encrypt possible downgrade"
                .to_string(),
        );
    }
    store.unseal_secrets_with_key(network, old_key)?;
    store.seal_secrets_with_key(network, new_key)?;
    let json = serde_json::to_string_pretty(&store)
        .map_err(|e| format!("failed to serialize pq timelock vaults: {e}"))?;
    let path = PqTimelockVaultStore::path_for(data_dir);
    let staged = StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

pub fn verify_sealed_pq_timelock_with_key(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
) -> Result<(), String> {
    let Some(store) = PqTimelockVaultStore::load(data_dir)? else {
        return Ok(());
    };
    if store.has_unsealed_secrets() {
        return Err(
            "pq_timelock_vaults.json contains unsealed plaintext secrets while wallet sidecars are sealed; possible downgrade or tampering"
                .to_string(),
        );
    }
    let payload = store.canonical_mac_payload()?;
    let expected =
        Wallet::compute_sidecar_mac_with_key(network, key, PQ_TIMELOCK_MAC_DOMAIN, &payload);
    store.verify_integrity_mac_bytes(expected, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::upgrades::{current_epoch_branch_id, UpgradeIndex};
    use fluxd_primitives::address::address_to_script_pubkey;
    use fluxd_primitives::transaction::{TxIn, TxOut, SAPLING_VERSION_GROUP_ID};
    use fluxd_script::interpreter::{p2sh_sigop_count, ScriptError};

    fn test_branch_id() -> u32 {
        let params = fluxd_consensus::params::chain_params(Network::Mainnet);
        let test_height =
            params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height + 10;
        current_epoch_branch_id(test_height, &params.consensus.upgrades)
    }

    fn sample_sapling_spend_tx(dest_script: Vec<u8>, value: i64, lock_time: u32) -> Transaction {
        Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0x42; 32],
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: CLTV_NON_FINAL_SEQUENCE,
            }],
            vout: vec![TxOut {
                value,
                script_pubkey: dest_script,
            }],
            lock_time,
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
    fn push_script_num_produces_canonical_minimal_encodings() {
        let cases: &[(i64, &[u8])] = &[
            (-1, &[OP_1NEGATE]),
            (0, &[OP_0]),
            (1, &[OP_1]),
            (16, &[OP_16]),
            (17, &[0x01, 0x11]),
            (127, &[0x01, 0x7f]),
            (128, &[0x02, 0x80, 0x00]),
            (32_767, &[0x02, 0xff, 0x7f]),
            (32_768, &[0x03, 0x00, 0x80, 0x00]),
            (2_000_000, &[0x03, 0x80, 0x84, 0x1e]),
            (500_000_000, &[0x04, 0x00, 0x65, 0xcd, 0x1d]),
            (1_800_000_000, &[0x04, 0x00, 0xd2, 0x49, 0x6b]),
            (2_147_483_648, &[0x05, 0x00, 0x00, 0x00, 0x80, 0x00]),
            (i64::from(u32::MAX), &[0x05, 0xff, 0xff, 0xff, 0xff, 0x00]),
        ];
        for &(val, expected) in cases {
            let mut buf = Vec::new();
            push_script_num(&mut buf, val);
            assert_eq!(
                buf.as_slice(),
                expected,
                "minimal encoding mismatch for {val}"
            );
            let mut pc = 0usize;
            assert_eq!(
                read_minimal_script_num(&buf, &mut pc),
                Some(val),
                "roundtrip decode mismatch for {val}"
            );
            assert_eq!(pc, buf.len());
        }
    }

    #[test]
    fn inheritance_vault_block_height_locktime_standard_vm_checks() {
        let secp = Secp256k1::new();
        let owner_sk = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let heir_sk = SecretKey::from_slice(&[0x22; 32]).unwrap();
        let wrong_sk = SecretKey::from_slice(&[0x33; 32]).unwrap();
        let owner_pk = PublicKey::from_secret_key(&secp, &owner_sk).serialize();
        let heir_pk = PublicKey::from_secret_key(&secp, &heir_sk).serialize();
        let owner_pre = [0xaa; 32];
        let heir_pre = [0xbb; 32];
        let heir_commit = sha256(&heir_pre);
        let locktime: u32 = 2_500_000;

        let vault = build_pq_inheritance_vault_with_secrets(
            &owner_pk,
            owner_pre,
            &heir_pk,
            heir_commit,
            Some(heir_pre),
            locktime,
            Network::Mainnet,
        )
        .expect("build inheritance vault");

        assert!(vault.address.starts_with("t3"));
        assert_eq!(vault.locktime_kind, LocktimeKind::BlockHeight);
        assert!(vault.redeem_script.len() <= MAX_SCRIPT_ELEMENT_SIZE);
        assert!((PQ_TIMELOCK_MIN_REDEEM_LEN..=PQ_TIMELOCK_MAX_REDEEM_LEN)
            .contains(&vault.redeem_script.len()));
        assert_eq!(script_sigop_count(&vault.redeem_script, true), 2);
        assert_eq!(
            address_to_script_pubkey(&vault.address, Network::Mainnet).unwrap(),
            vault.script_pubkey
        );
        let parsed = parse_pq_timelock_redeem_script(&vault.redeem_script).expect("parse");
        assert_eq!(parsed.locktime, locktime);
        assert_eq!(parsed.immediate_pubkey, owner_pk);
        assert_eq!(parsed.delayed_pubkey, heir_pk);

        let branch_id = test_branch_id();
        let dest = vault.script_pubkey.clone();

        // 1. Owner branch (OP_1) PASSES immediately even with tx.lock_time == 0 and final sequence.
        let mut owner_tx = sample_sapling_spend_tx(dest.clone(), 99_990_000, 0);
        owner_tx.vin[0].sequence = u32::MAX;
        sign_pq_timelock_spend(
            &mut owner_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Owner,
            &owner_sk,
            &owner_pre,
            &vault.redeem_script,
        )
        .expect("owner immediate spend passes STANDARD_SCRIPT_VERIFY_FLAGS");
        assert!(is_push_only(&owner_tx.vin[0].script_sig));
        assert_eq!(
            p2sh_sigop_count(&vault.script_pubkey, &owner_tx.vin[0].script_sig),
            2
        );

        // 2. Heir branch (OP_0) FAILS if tx.lock_time < locktime.
        let mut early_tx = sample_sapling_spend_tx(dest.clone(), 99_990_000, locktime - 1);
        sign_pq_timelock_input_raw(
            &mut early_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Heir,
            &heir_sk,
            &heir_pre,
            &vault.redeem_script,
        )
        .expect("raw sign early");
        assert_eq!(
            verify_script(
                &early_tx.vin[0].script_sig,
                &vault.script_pubkey,
                &early_tx,
                0,
                100_000_000,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            ),
            Err(ScriptError::LockTime)
        );

        // 3. Heir branch (OP_0) FAILS if nSequence == 0xffffffff even when tx.lock_time >= locktime.
        let mut final_seq_tx = sample_sapling_spend_tx(dest.clone(), 99_990_000, locktime);
        final_seq_tx.vin[0].sequence = u32::MAX;
        sign_pq_timelock_input_raw(
            &mut final_seq_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Heir,
            &heir_sk,
            &heir_pre,
            &vault.redeem_script,
        )
        .expect("raw sign final sequence");
        assert_eq!(
            verify_script(
                &final_seq_tx.vin[0].script_sig,
                &vault.script_pubkey,
                &final_seq_tx,
                0,
                100_000_000,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            ),
            Err(ScriptError::LockTime)
        );

        // 4. Heir branch (OP_0) FAILS on locktime domain mismatch (timestamp tx vs height vault).
        let mut wrong_domain_tx =
            sample_sapling_spend_tx(dest.clone(), 99_990_000, LOCKTIME_THRESHOLD + 100);
        sign_pq_timelock_input_raw(
            &mut wrong_domain_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Heir,
            &heir_sk,
            &heir_pre,
            &vault.redeem_script,
        )
        .expect("raw sign wrong domain");
        assert_eq!(
            verify_script(
                &wrong_domain_tx.vin[0].script_sig,
                &vault.script_pubkey,
                &wrong_domain_tx,
                0,
                100_000_000,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            ),
            Err(ScriptError::LockTime)
        );

        // 5. Heir branch FAILS with wrong preimage or wrong signing key.
        let mut wrong_pre_tx = sample_sapling_spend_tx(dest.clone(), 99_990_000, locktime);
        let mut bad_pre = heir_pre;
        bad_pre[0] ^= 0xff;
        assert!(sign_pq_timelock_spend(
            &mut wrong_pre_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Heir,
            &heir_sk,
            &bad_pre,
            &vault.redeem_script,
        )
        .is_err());
        assert!(sign_pq_timelock_spend(
            &mut wrong_pre_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Heir,
            &wrong_sk,
            &heir_pre,
            &vault.redeem_script,
        )
        .is_err());

        // 6. Heir branch PASSES when tx.lock_time >= locktime and sequence == 0xfffffffe!
        let mut heir_tx = sample_sapling_spend_tx(dest, 99_990_000, 0);
        sign_pq_timelock_spend(
            &mut heir_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Heir,
            &heir_sk,
            &heir_pre,
            &vault.redeem_script,
        )
        .expect("heir spend passes STANDARD_SCRIPT_VERIFY_FLAGS");
        assert_eq!(heir_tx.lock_time, locktime);
        assert_eq!(heir_tx.vin[0].sequence, CLTV_NON_FINAL_SEQUENCE);
        assert!(is_push_only(&heir_tx.vin[0].script_sig));

        // Tampering with preimage in the signed scriptSig must fail OP_EQUALVERIFY!
        let mut tampered = heir_tx.clone();
        let sig_len = tampered.vin[0].script_sig[0] as usize;
        tampered.vin[0].script_sig[1 + sig_len + 1] ^= 0x01;
        assert_eq!(
            verify_script(
                &tampered.vin[0].script_sig,
                &vault.script_pubkey,
                &tampered,
                0,
                100_000_000,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            ),
            Err(ScriptError::EvalFalse)
        );
    }

    #[test]
    fn inheritance_vault_unix_timestamp_locktime_including_post_2038_passes_standard_vm() {
        let secp = Secp256k1::new();
        let owner_sk = SecretKey::from_slice(&[0x41; 32]).unwrap();
        let heir_sk = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let owner_pk = PublicKey::from_secret_key(&secp, &owner_sk).serialize();
        let heir_pk = PublicKey::from_secret_key(&secp, &heir_sk).serialize();
        let owner_pre = [0x12; 32];
        let heir_pre = [0x34; 32];
        let heir_commit = sha256(&heir_pre);
        let branch_id = test_branch_id();

        // Test both 4-byte UNIX timestamp (2027) and 5-byte post-2038 UNIX timestamp (bit 31 set).
        for timestamp in [1_800_000_000u32, 2_200_000_000u32] {
            let vault = build_pq_inheritance_vault_with_secrets(
                &owner_pk,
                owner_pre,
                &heir_pk,
                heir_commit,
                Some(heir_pre),
                timestamp,
                Network::Mainnet,
            )
            .expect("build timestamp inheritance vault");
            assert_eq!(vault.locktime_kind, LocktimeKind::UnixTimestamp);
            assert!(vault.redeem_script.len() <= MAX_SCRIPT_ELEMENT_SIZE);

            // Too early fails with ScriptError::LockTime.
            let mut early =
                sample_sapling_spend_tx(vault.script_pubkey.clone(), 99_990_000, timestamp - 1);
            sign_pq_timelock_input_raw(
                &mut early,
                0,
                100_000_000,
                branch_id,
                TimelockSpendBranch::Heir,
                &heir_sk,
                &heir_pre,
                &vault.redeem_script,
            )
            .unwrap();
            assert_eq!(
                verify_script(
                    &early.vin[0].script_sig,
                    &vault.script_pubkey,
                    &early,
                    0,
                    100_000_000,
                    STANDARD_SCRIPT_VERIFY_FLAGS,
                    branch_id,
                ),
                Err(ScriptError::LockTime)
            );

            // At or after timestamp passes STANDARD_SCRIPT_VERIFY_FLAGS (including 5-byte CScriptNum!).
            let mut mature =
                sample_sapling_spend_tx(vault.script_pubkey.clone(), 99_990_000, timestamp);
            sign_pq_timelock_spend(
                &mut mature,
                0,
                100_000_000,
                branch_id,
                TimelockSpendBranch::Heir,
                &heir_sk,
                &heir_pre,
                &vault.redeem_script,
            )
            .expect("mature timestamp heir spend must pass");
        }
    }

    #[test]
    fn clawback_vault_emergency_immediate_and_hot_delayed_standard_vm_checks() {
        let secp = Secp256k1::new();
        let emergency_sk = SecretKey::from_slice(&[0x51; 32]).unwrap();
        let hot_sk = SecretKey::from_slice(&[0x52; 32]).unwrap();
        let emergency_pk = PublicKey::from_secret_key(&secp, &emergency_sk).serialize();
        let hot_pk = PublicKey::from_secret_key(&secp, &hot_sk).serialize();
        let emergency_pre = [0xc1; 32];
        let hot_pre = [0xd2; 32];
        let emergency_commit = sha256(&emergency_pre);
        let creation_height = 2_000_000;
        let delay_blocks = 144;
        let unlock_height = creation_height + delay_blocks;

        let vault = build_pq_clawback_vault_with_secrets(
            &emergency_pk,
            emergency_commit,
            Some(emergency_pre),
            &hot_pk,
            hot_pre,
            creation_height,
            delay_blocks,
            Network::Mainnet,
        )
        .expect("build clawback vault");

        assert!(vault.address.starts_with("t3"));
        assert_eq!(vault.unlock_locktime, unlock_height);
        assert!(vault.redeem_script.len() <= MAX_SCRIPT_ELEMENT_SIZE);
        assert_eq!(script_sigop_count(&vault.redeem_script, true), 2);

        let branch_id = test_branch_id();
        let dest = vault.script_pubkey.clone();

        // 1. Emergency clawback branch (OP_1) PASSES immediately at lock_time == 0!
        let mut emergency_tx = sample_sapling_spend_tx(dest.clone(), 99_990_000, 0);
        sign_pq_timelock_spend(
            &mut emergency_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Emergency,
            &emergency_sk,
            &emergency_pre,
            &vault.redeem_script,
        )
        .expect("emergency clawback passes immediately");
        assert!(is_push_only(&emergency_tx.vin[0].script_sig));

        // 2. Hot delayed branch (OP_0) FAILS if tx.lock_time < unlock_height!
        let mut hot_early = sample_sapling_spend_tx(dest.clone(), 99_990_000, unlock_height - 1);
        sign_pq_timelock_input_raw(
            &mut hot_early,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::HotDelayed,
            &hot_sk,
            &hot_pre,
            &vault.redeem_script,
        )
        .unwrap();
        assert_eq!(
            verify_script(
                &hot_early.vin[0].script_sig,
                &vault.script_pubkey,
                &hot_early,
                0,
                100_000_000,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            ),
            Err(ScriptError::LockTime)
        );

        // 3. Hot delayed branch FAILS if nSequence == 0xffffffff!
        let mut hot_final_seq = sample_sapling_spend_tx(dest.clone(), 99_990_000, unlock_height);
        hot_final_seq.vin[0].sequence = u32::MAX;
        sign_pq_timelock_input_raw(
            &mut hot_final_seq,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::HotDelayed,
            &hot_sk,
            &hot_pre,
            &vault.redeem_script,
        )
        .unwrap();
        assert_eq!(
            verify_script(
                &hot_final_seq.vin[0].script_sig,
                &vault.script_pubkey,
                &hot_final_seq,
                0,
                100_000_000,
                STANDARD_SCRIPT_VERIFY_FLAGS,
                branch_id,
            ),
            Err(ScriptError::LockTime)
        );

        // 4. Hot delayed branch PASSES at unlock_height with sequence == 0xfffffffe!
        let mut hot_ok = sample_sapling_spend_tx(dest, 99_990_000, 0);
        sign_pq_timelock_spend(
            &mut hot_ok,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::HotDelayed,
            &hot_sk,
            &hot_pre,
            &vault.redeem_script,
        )
        .expect("hot delayed spend passes at unlock_height");
        assert_eq!(hot_ok.lock_time, unlock_height);
        assert_eq!(hot_ok.vin[0].sequence, CLTV_NON_FINAL_SEQUENCE);
        assert!(is_push_only(&hot_ok.vin[0].script_sig));

        // 5. Delay validation rejects delay_blocks == 0 and overflow into timestamp domain.
        assert!(build_pq_clawback_vault_with_secrets(
            &emergency_pk,
            emergency_commit,
            None,
            &hot_pk,
            hot_pre,
            creation_height,
            0,
            Network::Mainnet,
        )
        .is_err());
        assert!(build_pq_clawback_vault_with_secrets(
            &emergency_pk,
            emergency_commit,
            None,
            &hot_pk,
            hot_pre,
            LOCKTIME_THRESHOLD - 5,
            10,
            Network::Mainnet,
        )
        .is_err());
    }

    #[test]
    fn mempool_alarm_scanner_detects_exact_vault_and_branch() {
        let secp = Secp256k1::new();
        let branch_id = test_branch_id();

        let owner_sk = SecretKey::from_slice(&[0x61; 32]).unwrap();
        let heir_sk = SecretKey::from_slice(&[0x62; 32]).unwrap();
        let owner_pk = PublicKey::from_secret_key(&secp, &owner_sk).serialize();
        let heir_pk = PublicKey::from_secret_key(&secp, &heir_sk).serialize();
        let owner_pre = [0x11; 32];
        let heir_pre = [0x22; 32];
        let inh = build_pq_inheritance_vault_with_secrets(
            &owner_pk,
            owner_pre,
            &heir_pk,
            sha256(&heir_pre),
            Some(heir_pre),
            2_100_000,
            Network::Mainnet,
        )
        .unwrap();

        let emerg_sk = SecretKey::from_slice(&[0x63; 32]).unwrap();
        let hot_sk = SecretKey::from_slice(&[0x64; 32]).unwrap();
        let emerg_pk = PublicKey::from_secret_key(&secp, &emerg_sk).serialize();
        let hot_pk = PublicKey::from_secret_key(&secp, &hot_sk).serialize();
        let emerg_pre = [0x33; 32];
        let hot_pre = [0x44; 32];
        let claw = build_pq_clawback_vault_with_secrets(
            &emerg_pk,
            sha256(&emerg_pre),
            Some(emerg_pre),
            &hot_pk,
            hot_pre,
            2_000_000,
            100,
            Network::Mainnet,
        )
        .unwrap();

        let vaults = vec![
            PqTimelockVaultRecord {
                kind: PqTimelockVaultKind::Inheritance,
                address: inh.address.clone(),
                label: Some("estate".to_string()),
                redeem_script_hex: hex_encode(&inh.redeem_script),
                locktime: inh.locktime,
                locktime_kind: inh.locktime_kind,
                creation_height: None,
                delay_blocks: None,
                immediate_pubkey_hex: hex_encode(&inh.owner_pubkey),
                immediate_commit_hex: hex_encode(&inh.owner_commit),
                immediate_privkey_wif: None,
                immediate_preimage_hex: None,
                delayed_pubkey_hex: hex_encode(&inh.heir_pubkey),
                delayed_commit_hex: hex_encode(&inh.heir_commit),
                delayed_privkey_wif: None,
                delayed_preimage_hex: None,
                created_at: 1,
                archived: false,
                spent_txid: None,
                spent_branch: None,
                pending_spend_txid: None,
                pending_spend_branch: None,
            },
            PqTimelockVaultRecord {
                kind: PqTimelockVaultKind::Clawback,
                address: claw.address.clone(),
                label: Some("treasury".to_string()),
                redeem_script_hex: hex_encode(&claw.redeem_script),
                locktime: claw.unlock_locktime,
                locktime_kind: LocktimeKind::BlockHeight,
                creation_height: Some(claw.creation_height),
                delay_blocks: Some(claw.delay_blocks),
                immediate_pubkey_hex: hex_encode(&claw.emergency_pubkey),
                immediate_commit_hex: hex_encode(&claw.emergency_commit),
                immediate_privkey_wif: None,
                immediate_preimage_hex: None,
                delayed_pubkey_hex: hex_encode(&claw.hot_pubkey),
                delayed_commit_hex: hex_encode(&claw.hot_commit),
                delayed_privkey_wif: None,
                delayed_preimage_hex: None,
                created_at: 2,
                archived: false,
                spent_txid: None,
                spent_branch: None,
                pending_spend_txid: None,
                pending_spend_branch: None,
            },
        ];

        // Build one heir spend and one hot-delayed clawback spend and insert into mempool.
        let mut heir_tx = sample_sapling_spend_tx(inh.script_pubkey.clone(), 99_990_000, 0);
        heir_tx.vin[0].prevout = OutPoint {
            hash: [0x01; 32],
            index: 0,
        };
        sign_pq_timelock_spend(
            &mut heir_tx,
            0,
            100_000_000,
            branch_id,
            TimelockSpendBranch::Heir,
            &heir_sk,
            &heir_pre,
            &inh.redeem_script,
        )
        .unwrap();

        let mut hot_tx = sample_sapling_spend_tx(claw.script_pubkey.clone(), 49_990_000, 0);
        hot_tx.vin[0].prevout = OutPoint {
            hash: [0x02; 32],
            index: 1,
        };
        sign_pq_timelock_spend(
            &mut hot_tx,
            0,
            50_000_000,
            branch_id,
            TimelockSpendBranch::HotDelayed,
            &hot_sk,
            &hot_pre,
            &claw.redeem_script,
        )
        .unwrap();

        let mut mempool = Mempool::new(1024 * 1024);
        for (tx, val_in, fee) in [
            (heir_tx, 100_000_000i64, 10_000i64),
            (hot_tx, 50_000_000i64, 10_000i64),
        ] {
            let raw = tx.consensus_encode().unwrap();
            let txid = tx.txid().unwrap();
            let spent_outpoints = tx.vin.iter().map(|i| i.prevout.clone()).collect();
            mempool
                .insert(crate::mempool::MempoolEntry {
                    txid,
                    tx,
                    raw,
                    time: 100,
                    height: 2_100_000,
                    fee,
                    value_in: val_in,
                    modified_size: 300,
                    priority: 0.0,
                    was_clear_at_entry: true,
                    fee_delta: 0,
                    priority_delta: 0.0,
                    spent_outpoints,
                    parents: Vec::new(),
                    sigops: 2,
                })
                .unwrap();
        }

        let alerts = scan_mempool_for_vault_alerts(&vaults, &mempool, |op| {
            if op.hash == [0x01; 32] {
                Some((inh.script_pubkey.clone(), 100_000_000))
            } else if op.hash == [0x02; 32] {
                Some((claw.script_pubkey.clone(), 50_000_000))
            } else {
                None
            }
        });
        assert_eq!(alerts.len(), 2);

        let heir_alert = alerts
            .iter()
            .find(|a| a.vault_address == inh.address)
            .expect("heir alert");
        assert_eq!(heir_alert.branch, TimelockSpendBranch::Heir);
        assert_eq!(heir_alert.severity, "high");
        assert_eq!(heir_alert.value_zat, Some(100_000_000));
        assert!(heir_alert.message.contains("rejects conflicting spends"));
        assert!(!heir_alert.message.contains("override before confirmation"));

        let hot_alert = alerts
            .iter()
            .find(|a| a.vault_address == claw.address)
            .expect("hot alert");
        assert_eq!(hot_alert.branch, TimelockSpendBranch::HotDelayed);
        assert_eq!(hot_alert.severity, "critical");
        assert_eq!(hot_alert.value_zat, Some(50_000_000));
        assert!(hot_alert.message.contains("rejects conflicting spends"));
        assert!(hot_alert
            .message
            .contains("keeping the emergency key offline"));
        assert!(!hot_alert
            .message
            .contains("Sweep immediately with the emergency cold key"));
    }

    #[test]
    fn timelock_store_encrypted_wallet_seal_unseal_and_passphrase_rotation_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-pq-timelock-seal-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut wallet = Wallet::load_or_create(&dir, Network::Mainnet).unwrap();
        let (owner_sk, owner_pk) = generate_fresh_keypair().unwrap();
        let (heir_sk, heir_pk) = generate_fresh_keypair().unwrap();
        let owner_pre = *generate_fresh_preimage().expect("owner pre");
        let heir_pre = *generate_fresh_preimage().expect("heir pre");
        let spec = build_pq_inheritance_vault_with_secrets(
            &owner_pk,
            owner_pre,
            &heir_pk,
            sha256(&heir_pre),
            Some(heir_pre),
            2_500_000,
            Network::Mainnet,
        )
        .unwrap();

        let owner_wif = encode_secret_key_wif(&owner_sk, Network::Mainnet);
        let heir_wif = encode_secret_key_wif(&heir_sk, Network::Mainnet);
        let owner_pre_hex = hex_encode(&owner_pre);
        let heir_pre_hex = hex_encode(&heir_pre);

        let mut store = PqTimelockVaultStore::new();
        store.vaults.push(PqTimelockVaultRecord {
            kind: PqTimelockVaultKind::Inheritance,
            address: spec.address.clone(),
            label: Some("family-vault".to_string()),
            redeem_script_hex: hex_encode(&spec.redeem_script),
            locktime: spec.locktime,
            locktime_kind: spec.locktime_kind,
            creation_height: None,
            delay_blocks: None,
            immediate_pubkey_hex: hex_encode(&spec.owner_pubkey),
            immediate_commit_hex: hex_encode(&spec.owner_commit),
            immediate_privkey_wif: Some(owner_wif.clone()),
            immediate_preimage_hex: Some(owner_pre_hex.clone()),
            delayed_pubkey_hex: hex_encode(&spec.heir_pubkey),
            delayed_commit_hex: hex_encode(&spec.heir_commit),
            delayed_privkey_wif: Some(heir_wif.clone()),
            delayed_preimage_hex: Some(heir_pre_hex.clone()),
            created_at: 12345,
            archived: false,
            spent_txid: None,
            spent_branch: None,
            pending_spend_txid: None,
            pending_spend_branch: None,
        });
        store.save_with_wallet(&dir, &wallet).unwrap();

        // Encrypt wallet -> pq_timelock_vaults.json MUST be sealed on disk automatically!
        wallet
            .encryptwallet("vault-secret-passphrase-1")
            .expect("encryptwallet seals pq_timelock_vaults.json");

        let on_disk_raw = fs::read_to_string(PqTimelockVaultStore::path_for(&dir)).unwrap();
        assert!(!on_disk_raw.contains(&owner_wif));
        assert!(!on_disk_raw.contains(&heir_wif));
        assert!(!on_disk_raw.contains(&owner_pre_hex));
        assert!(!on_disk_raw.contains(&heir_pre_hex));

        let on_disk = PqTimelockVaultStore::load(&dir).unwrap().unwrap();
        assert!(on_disk.is_sealed());
        assert!(!on_disk.has_unsealed_secrets());

        // Locked wallet MUST fail to unseal.
        assert!(PqTimelockVaultStore::load_or_create_with_wallet(&dir, &wallet).is_err());

        // Unlock wallet -> unseal recovers exact secrets.
        wallet
            .walletpassphrase("vault-secret-passphrase-1", 60)
            .unwrap();
        let unsealed = PqTimelockVaultStore::load_or_create_with_wallet(&dir, &wallet).unwrap();
        assert_eq!(
            unsealed.vaults[0].immediate_privkey_wif.as_deref(),
            Some(owner_wif.as_str())
        );
        assert_eq!(
            unsealed.vaults[0].immediate_preimage_hex.as_deref(),
            Some(owner_pre_hex.as_str())
        );
        assert_eq!(
            unsealed.vaults[0].delayed_privkey_wif.as_deref(),
            Some(heir_wif.as_str())
        );
        assert_eq!(
            unsealed.vaults[0].delayed_preimage_hex.as_deref(),
            Some(heir_pre_hex.as_str())
        );

        // Rotate wallet passphrase -> pq_timelock_vaults.json re-encrypts cleanly!
        wallet
            .walletpassphrasechange("vault-secret-passphrase-1", "vault-secret-passphrase-2")
            .expect("passphrase change re-encrypts pq_timelock_vaults.json");
        wallet.walletlock().unwrap();
        wallet
            .walletpassphrase("vault-secret-passphrase-2", 60)
            .unwrap();
        let rotated = PqTimelockVaultStore::load_or_create_with_wallet(&dir, &wallet).unwrap();
        assert_eq!(
            rotated.vaults[0].immediate_preimage_hex.as_deref(),
            Some(owner_pre_hex.as_str())
        );
        assert_eq!(
            rotated.vaults[0].delayed_privkey_wif.as_deref(),
            Some(heir_wif.as_str())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn boundary_locktimes_satisfy_minimaldata_cleanstack_pushonly_and_size_limits() {
        let secp = Secp256k1::new();
        let owner_sk = SecretKey::from_slice(&[0x71; 32]).unwrap();
        let heir_sk = SecretKey::from_slice(&[0x72; 32]).unwrap();
        let owner_pk = PublicKey::from_secret_key(&secp, &owner_sk).serialize();
        let heir_pk = PublicKey::from_secret_key(&secp, &heir_sk).serialize();
        let owner_pre = [0x5a; 32];
        let heir_pre = [0xa5; 32];
        let heir_commit = sha256(&heir_pre);
        let branch_id = test_branch_id();

        let boundary_locktimes = [
            1u32,
            16,
            17,
            127,
            128,
            32_767,
            32_768,
            499_999_999,
            500_000_000,
            2_147_483_648,
            u32::MAX,
        ];
        for locktime in boundary_locktimes {
            let vault = build_pq_inheritance_vault_with_secrets(
                &owner_pk,
                owner_pre,
                &heir_pk,
                heir_commit,
                Some(heir_pre),
                locktime,
                Network::Mainnet,
            )
            .expect("boundary locktime vault");
            assert!(vault.redeem_script.len() <= MAX_SCRIPT_ELEMENT_SIZE);
            assert_eq!(script_sigop_count(&vault.redeem_script, true), 2);
            assert_eq!(
                parse_pq_timelock_redeem_script(&vault.redeem_script)
                    .expect("parse boundary")
                    .locktime,
                locktime
            );

            let mut tx = sample_sapling_spend_tx(vault.script_pubkey.clone(), 99_990_000, 0);
            sign_pq_timelock_spend(
                &mut tx,
                0,
                100_000_000,
                branch_id,
                TimelockSpendBranch::Heir,
                &heir_sk,
                &heir_pre,
                &vault.redeem_script,
            )
            .expect("heir spend at boundary locktime passes STANDARD_SCRIPT_VERIFY_FLAGS");
            assert!(is_push_only(&tx.vin[0].script_sig));

            // Prepending an extra stack element must fail CLEANSTACK!
            let mut unclean = vec![OP_0];
            unclean.extend_from_slice(&tx.vin[0].script_sig);
            assert_eq!(
                verify_script(
                    &unclean,
                    &vault.script_pubkey,
                    &tx,
                    0,
                    100_000_000,
                    STANDARD_SCRIPT_VERIFY_FLAGS,
                    branch_id,
                ),
                Err(ScriptError::CleanStack)
            );
        }
    }
}
