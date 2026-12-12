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

use crate::pq_vault::{
    parse_pq_vault_redeem_script, pq_vault_script_pubkey, PQ_VAULT_PREIMAGE_LEN,
    PQ_VAULT_REDEEM_SCRIPT_LEN,
};
use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_primitives::address::{script_pubkey_to_address, secret_key_to_wif, wif_to_secret_key};
use fluxd_primitives::hash::hex_encode;
use fluxd_primitives::hash::sha256;
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{
    is_push_only, script_sigop_count, verify_script, MAX_SCRIPT_ELEMENT_SIZE,
    STANDARD_SCRIPT_VERIFY_FLAGS,
};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
use secp256k1::{Message, PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;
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
    let secp = fluxd_crypto::crypto_rng::randomized_secp();
    let sk = fluxd_crypto::crypto_rng::generate_secp256k1_secret()?;
    let pk = PublicKey::from_secret_key(secp, &sk).serialize();
    Ok((sk, pk))
}

/// Generates a fresh CSPRNG 256-bit (32-byte) SHA-256 preimage, failing closed on OS RNG error.
pub fn generate_fresh_preimage() -> Result<zeroize::Zeroizing<[u8; PQ_VAULT_PREIMAGE_LEN]>, String>
{
    fluxd_crypto::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()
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
    let secp = fluxd_crypto::crypto_rng::randomized_secp();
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
    let mut sig = fluxd_crypto::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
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

fn cast_to_bool(data: &[u8]) -> bool {
    for (idx, &byte) in data.iter().enumerate() {
        if byte != 0 {
            return !(idx == data.len() - 1 && byte == 0x80);
        }
    }
    false
}

/// Parses a push-only `scriptSig` into its sequence of pushed stack elements.
pub fn parse_push_only_items(script_sig: &[u8]) -> Option<Vec<Vec<u8>>> {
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

pub fn timelock_branch_from_items(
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
