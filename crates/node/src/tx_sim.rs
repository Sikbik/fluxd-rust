//! Read-only consensus VM dry-run transaction simulator (`tx simulate` / `simulatetransaction`).
//!
//! Evaluates raw serialized Flux transactions against the real `fluxd-script` consensus
//! interpreter (`STANDARD_SCRIPT_VERIFY_FLAGS` and `BLOCK_SCRIPT_VERIFY_FLAGS`), real sigop
//! counting, coinbase maturity, `nLockTime` finality, and mempool standardness policy without
//! mutating `ChainState`, `Mempool`, `Wallet`, or broadcasting over P2P.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::is_final_tx;
use fluxd_consensus::constants::{
    COINBASE_MATURITY, MAX_BLOCK_SIGOPS, MAX_TX_SIZE_AFTER_SAPLING, MAX_TX_SIZE_BEFORE_SAPLING,
    OVERWINTER_MIN_TX_VERSION, SAPLING_MAX_TX_VERSION, SAPLING_MIN_TX_VERSION,
    SPROUT_MIN_TX_VERSION, TX_EXPIRING_SOON_THRESHOLD, TX_EXPIRY_HEIGHT_THRESHOLD,
};
use fluxd_consensus::money::{money_range, COIN, MAX_MONEY};
use fluxd_consensus::params::{hash256_from_hex, ChainParams, Network};
use fluxd_consensus::upgrades::{current_epoch_branch_id, network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_fluxnode::validation as fluxnode_validation;
use fluxd_primitives::address::script_pubkey_to_address;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{
    has_flux_tx_delegates_feature, FluxnodeTx, FluxnodeTxV6, Transaction,
    FLUXNODE_INTERNAL_NORMAL_TX_VERSION, FLUXNODE_INTERNAL_P2SH_TX_VERSION,
    FLUXNODE_TX_UPGRADEABLE_VERSION, FLUXNODE_TX_VERSION, OVERWINTER_VERSION_GROUP_ID,
    SAPLING_VERSION_GROUP_ID,
};
use fluxd_script::interpreter::{
    is_p2sh, is_push_only, p2sh_sigop_count, script_sigop_count, verify_script_with_precomputed,
    BLOCK_SCRIPT_VERIFY_FLAGS, MAX_SCRIPT_ELEMENT_SIZE, MAX_SCRIPT_SIZE,
    STANDARD_SCRIPT_VERIFY_FLAGS,
};
use fluxd_script::sighash::{
    PrecomputedTransactionData, SIGHASH_ALL, SIGHASH_ANYONECANPAY, SIGHASH_NONE, SIGHASH_SINGLE,
};
use fluxd_script::standard::{classify_script_pubkey, ScriptType};
use fluxd_shielded::{verify_transaction, ShieldedParams};
use fluxd_storage::KeyValueStore;
use serde::{Deserialize, Serialize};

use crate::mempool::{
    dust_threshold, is_dust, is_standard_op_return, signals_opt_in_rbf, Mempool, MempoolPolicy,
    MempoolPrevout, ASYNC_RPC_OPERATION_DEFAULT_MINERS_FEE, FREE_TX_SIZE_LIMIT,
};
use crate::p2p::sanitize_terminal_text;
use crate::pq_vault::{parse_pq_multisig_redeem_script, parse_pq_vault_redeem_script};
use crate::ssp::parse_2of2_redeem_script;
use crate::stats::hash256_to_hex;

/// Maximum raw transaction size accepted for simulation decoding (4 MiB).
/// Larger than `MAX_BLOCK_SIZE` so oversized transactions still decode and report
/// a structured rejection reason while bounding memory allocation.
pub const MAX_SIM_RAW_TX_BYTES: usize = 4 * 1024 * 1024;

/// Default reference relay fee rate (zat/kB) used to compute dust warnings when
/// a caller runs with `min_relay_fee_per_kb == 0`.
pub const REFERENCE_DUST_RELAY_FEE_PER_KB: i64 = 100;

/// Fee-rate threshold (sat/B) above which an excessive-fee warning is emitted.
pub const HIGH_FEE_RATE_WARN_SAT_PER_BYTE: f64 = 1_000.0;

/// Bounds for human-readable script disassembly to prevent output DoS on huge scripts.
const MAX_DISASM_TOKENS: usize = 128;
const MAX_DISASM_BYTES: usize = 2_048;

const OP_0: u8 = 0x00;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_1NEGATE: u8 = 0x4f;
const OP_RESERVED: u8 = 0x50;
const OP_1: u8 = 0x51;
const OP_16: u8 = 0x60;
const OP_RETURN: u8 = 0x6a;
const OP_CHECKMULTISIG: u8 = 0xae;
const OP_CHECKLOCKTIMEVERIFY: u8 = 0xb1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TxSimError {
    InvalidHex(String),
    DecodeFailed(String),
    Storage(String),
}

impl fmt::Display for TxSimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TxSimError::InvalidHex(msg) => write!(f, "invalid transaction hex: {msg}"),
            TxSimError::DecodeFailed(msg) => write!(f, "transaction decode failed: {msg}"),
            TxSimError::Storage(msg) => write!(f, "storage lookup failed: {msg}"),
        }
    }
}

impl std::error::Error for TxSimError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ScriptKind {
    #[serde(rename = "P2PKH")]
    P2pkh,
    #[serde(rename = "P2SH")]
    P2sh,
    // Retain the original JSON tags for offline reports. The display
    // labels in as_str describe the spending conditions.
    #[serde(rename = "PQ Hash Vault (1-of-1)")]
    PqHashVault1of1,
    #[serde(rename = "PQ Multisig Vault (2-of-2)")]
    PqMultisigVault2of2,
    #[serde(rename = "PQ Timelock / CLTV Vault")]
    PqTimelockCltvVault,
    #[serde(rename = "SSP 2-of-2 Multisig")]
    Ssp2of2Multisig,
    #[serde(rename = "M-of-N Multisig")]
    Multisig,
    #[serde(rename = "OP_RETURN")]
    OpReturn,
    #[serde(rename = "P2PK")]
    P2pk,
    #[serde(rename = "Custom")]
    Custom,
}

impl ScriptKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ScriptKind::P2pkh => "P2PKH",
            ScriptKind::P2sh => "P2SH",
            ScriptKind::PqHashVault1of1 => "Hash Vault (1-of-1)",
            ScriptKind::PqMultisigVault2of2 => "Hash Vault (2-of-2)",
            ScriptKind::PqTimelockCltvVault => "Time-Locked Vault (CLTV)",
            ScriptKind::Ssp2of2Multisig => "SSP 2-of-2 Multisig",
            ScriptKind::Multisig => "M-of-N Multisig",
            ScriptKind::OpReturn => "OP_RETURN",
            ScriptKind::P2pk => "P2PK",
            ScriptKind::Custom => "Custom",
        }
    }
}

impl fmt::Display for ScriptKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrevoutSource {
    Override,
    Confirmed,
    Mempool,
    Missing,
}

impl fmt::Display for PrevoutSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PrevoutSource::Override => write!(f, "Override"),
            PrevoutSource::Confirmed => write!(f, "Confirmed"),
            PrevoutSource::Mempool => write!(f, "Mempool"),
            PrevoutSource::Missing => write!(f, "Missing"),
        }
    }
}

/// Synthetic or explicitly supplied prevout for offline simulation or pre-deposit testing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SimPrevoutOverride {
    pub txid: Hash256,
    pub vout: u32,
    pub value: i64,
    pub script_pubkey: Vec<u8>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub is_coinbase: bool,
}

/// Optional overrides controlling tip context and shielded proof checks during simulation.
#[derive(Clone, Debug, Default)]
pub struct SimOptions {
    pub tip_height_override: Option<i32>,
    pub tip_time_override: Option<i64>,
    pub check_shielded: bool,
    pub shielded_params: Option<Arc<ShieldedParams>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimInputTrace {
    pub index: usize,
    pub prevout_txid: String,
    pub prevout_vout: u32,
    pub sequence: u32,
    pub prevout_source: PrevoutSource,
    pub prevout_height: Option<u32>,
    pub is_coinbase: bool,
    pub coinbase_confirmations: Option<i64>,
    pub coinbase_mature: Option<bool>,
    pub value_zat: Option<i64>,
    pub address: Option<String>,
    pub script_type: ScriptKind,
    pub multisig_policy: Option<String>,
    pub script_pubkey_hex: Option<String>,
    pub script_pubkey_asm: Option<String>,
    pub script_sig_hex: String,
    pub script_sig_asm: String,
    pub script_sig_bytes: usize,
    pub script_sig_push_only: bool,
    pub redeem_script_hex: Option<String>,
    pub redeem_script_asm: Option<String>,
    pub redeem_script_bytes: Option<usize>,
    pub sighash_type: Option<String>,
    pub sighash_types: Vec<String>,
    pub sigops: u32,
    pub vm_status: String,
    pub standard_script_valid: Option<bool>,
    pub consensus_script_valid: Option<bool>,
    pub vm_error: Option<String>,
    pub duplicate_input: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimOutputTrace {
    pub index: usize,
    pub value_zat: i64,
    pub address: Option<String>,
    pub script_type: ScriptKind,
    pub multisig_policy: Option<String>,
    pub script_pubkey_hex: String,
    pub script_pubkey_asm: String,
    pub is_dust: bool,
    pub dust_threshold_zat: Option<i64>,
    pub is_op_return: bool,
    pub sigops: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimulationReport {
    pub verdict: String,
    pub standard_valid: bool,
    pub consensus_valid: bool,
    pub network: String,
    pub txid: String,
    pub version: i32,
    pub overwintered: bool,
    pub version_group_id: u32,
    pub size_bytes: usize,
    pub lock_time: u32,
    pub expiry_height: u32,
    pub locktime_ready: bool,
    pub tip_height: i32,
    pub next_height: i32,
    pub tip_time: i64,
    pub consensus_branch_id: String,
    pub total_in_zat: Option<i64>,
    pub total_out_zat: i64,
    pub value_balance_zat: i64,
    pub fee_zat: Option<i64>,
    pub fee_rate_sat_per_byte: Option<f64>,
    pub sigops: u32,
    pub max_standard_sigops: u32,
    pub shielded_joinsplits: usize,
    pub shielded_spends: usize,
    pub shielded_outputs: usize,
    pub inputs: Vec<SimInputTrace>,
    pub outputs: Vec<SimOutputTrace>,
    pub warnings: Vec<String>,
    pub rejections: Vec<String>,
}

// ---------------------------------------------------------------------------
// Script Parsing, Classification, Disassembly, and Sighash Inspection
// ---------------------------------------------------------------------------

/// Steps one opcode + optional immediate push data slice from `script`.
/// Returns `None` if `pc >= script.len()` or immediate pushdata is truncated.
fn next_script_op<'a>(script: &'a [u8], pc: &mut usize) -> Option<(u8, &'a [u8])> {
    let opcode = *script.get(*pc)?;
    *pc += 1;
    if opcode <= OP_PUSHDATA4 {
        let len = if opcode < OP_PUSHDATA1 {
            opcode as usize
        } else if opcode == OP_PUSHDATA1 {
            let len = *script.get(*pc)? as usize;
            *pc += 1;
            len
        } else if opcode == OP_PUSHDATA2 {
            if script.len().saturating_sub(*pc) < 2 {
                return None;
            }
            let len = u16::from_le_bytes([script[*pc], script[*pc + 1]]) as usize;
            *pc += 2;
            len
        } else {
            if script.len().saturating_sub(*pc) < 4 {
                return None;
            }
            let len = u32::from_le_bytes([
                script[*pc],
                script[*pc + 1],
                script[*pc + 2],
                script[*pc + 3],
            ]) as usize;
            *pc += 4;
            len
        };
        if script.len().saturating_sub(*pc) < len {
            return None;
        }
        let data = &script[*pc..*pc + len];
        *pc += len;
        Some((opcode, data))
    } else {
        Some((opcode, &[]))
    }
}

/// Parses a push-only script into its pushed stack items.
/// Returns `None` if any non-push opcode or truncated push is encountered.
fn parse_push_only_items(script: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut pc = 0usize;
    let mut items = Vec::new();
    while pc < script.len() {
        let (opcode, data) = next_script_op(script, &mut pc)?;
        match opcode {
            OP_0 => items.push(Vec::new()),
            0x01..=OP_PUSHDATA4 => items.push(data.to_vec()),
            OP_1NEGATE => items.push(vec![0x81]),
            OP_1..=OP_16 => items.push(vec![opcode - OP_1 + 1]),
            _ => return None,
        }
    }
    Some(items)
}

/// Extracts the final push element (redeemScript) from a push-only P2SH `scriptSig`.
pub fn extract_p2sh_redeem_script(script_sig: &[u8]) -> Option<Vec<u8>> {
    if script_sig.is_empty() {
        return None;
    }
    let items = parse_push_only_items(script_sig)?;
    let last = items.into_iter().last()?;
    if last.is_empty() {
        return None;
    }
    Some(last)
}

/// Returns `true` if `script` contains `target_opcode` as an actual opcode (ignoring push data).
fn script_has_opcode(script: &[u8], target_opcode: u8) -> bool {
    let mut pc = 0usize;
    while pc < script.len() {
        let Some((opcode, _)) = next_script_op(script, &mut pc) else {
            return false;
        };
        if opcode == target_opcode {
            return true;
        }
    }
    false
}

fn is_valid_pubkey_bytes(bytes: &[u8]) -> bool {
    match bytes.first().copied() {
        Some(0x02 | 0x03) => bytes.len() == 33,
        Some(0x04) => bytes.len() == 65,
        _ => false,
    }
}

/// Parses a standard bare `OP_m <pk1> ... <pkn> OP_n OP_CHECKMULTISIG` script (`1 <= m <= n <= 16`).
pub fn parse_multisig_script(script: &[u8]) -> Option<(u8, u8)> {
    let mut pc = 0usize;
    let (m_op, _) = next_script_op(script, &mut pc)?;
    if !(OP_1..=OP_16).contains(&m_op) {
        return None;
    }
    let m = m_op - OP_1 + 1;

    let mut pubkey_count: u8 = 0;
    let n_op = loop {
        let (op, data) = next_script_op(script, &mut pc)?;
        if (0x01..=OP_PUSHDATA4).contains(&op) {
            if !is_valid_pubkey_bytes(data) {
                return None;
            }
            pubkey_count = pubkey_count.checked_add(1)?;
            if pubkey_count > 16 {
                return None;
            }
        } else {
            break op;
        }
    };

    if !(OP_1..=OP_16).contains(&n_op) {
        return None;
    }
    let n = n_op - OP_1 + 1;
    if n != pubkey_count || m > n {
        return None;
    }

    let (final_op, _) = next_script_op(script, &mut pc)?;
    if final_op != OP_CHECKMULTISIG || pc != script.len() {
        return None;
    }
    Some((m, n))
}

fn is_ssp_2of2_redeem_script(script: &[u8]) -> bool {
    let Some(pubkeys) = parse_2of2_redeem_script(script) else {
        return false;
    };
    is_valid_pubkey_bytes(&pubkeys[0]) && is_valid_pubkey_bytes(&pubkeys[1])
}

/// Classifies a Flux `scriptPubKey` (and optional P2SH `redeemScript`) into a human-readable kind.
pub fn classify_script_type(script_pubkey: &[u8], redeem_script: Option<&[u8]>) -> ScriptKind {
    if script_pubkey.first().copied() == Some(OP_RETURN) {
        return ScriptKind::OpReturn;
    }

    match classify_script_pubkey(script_pubkey) {
        ScriptType::P2Pkh => ScriptKind::P2pkh,
        ScriptType::P2Pk => ScriptKind::P2pk,
        ScriptType::P2Sh => {
            if let Some(redeem) = redeem_script {
                if parse_pq_vault_redeem_script(redeem).is_some() {
                    return ScriptKind::PqHashVault1of1;
                }
                if parse_pq_multisig_redeem_script(redeem).is_some() {
                    return ScriptKind::PqMultisigVault2of2;
                }
                if script_has_opcode(redeem, OP_CHECKLOCKTIMEVERIFY) {
                    return ScriptKind::PqTimelockCltvVault;
                }
                if is_ssp_2of2_redeem_script(redeem) {
                    return ScriptKind::Ssp2of2Multisig;
                }
                if parse_multisig_script(redeem).is_some() {
                    return ScriptKind::Multisig;
                }
            }
            ScriptKind::P2sh
        }
        ScriptType::P2Wpkh | ScriptType::P2Wsh | ScriptType::Unknown => {
            if script_has_opcode(script_pubkey, OP_CHECKLOCKTIMEVERIFY) {
                ScriptKind::PqTimelockCltvVault
            } else if parse_multisig_script(script_pubkey).is_some() {
                ScriptKind::Multisig
            } else {
                ScriptKind::Custom
            }
        }
    }
}

/// Disassembles raw script bytes into bounded, human-readable opcodes and push lengths,
/// e.g. `OP_SHA256 <32B> OP_EQUALVERIFY <33B> OP_CHECKSIG`.
pub fn disassemble_script(script: &[u8]) -> String {
    if script.is_empty() {
        return String::new();
    }

    let capped_len = script.len().min(MAX_SCRIPT_SIZE);
    let view = &script[..capped_len];
    let mut pc = 0usize;
    let mut out = String::new();
    let mut tokens = 0usize;

    while pc < view.len() {
        if tokens >= MAX_DISASM_TOKENS || out.len() >= MAX_DISASM_BYTES {
            let remaining = script.len().saturating_sub(pc);
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&format!("... (+{remaining}B truncated)"));
            return out;
        }

        let start_pc = pc;
        let Some((opcode, data)) = next_script_op(view, &mut pc) else {
            let remaining = script.len().saturating_sub(start_pc);
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&format!("<INVALID_PUSHDATA +{remaining}B>"));
            return out;
        };

        let token = if opcode == OP_0 {
            "OP_0".to_string()
        } else if opcode <= OP_PUSHDATA4 {
            format!("<{}B>", data.len())
        } else {
            opcode_label(opcode)
        };

        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&token);
        tokens += 1;
    }

    if script.len() > capped_len {
        let remaining = script.len() - capped_len;
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&format!("... (+{remaining}B truncated)"));
    }

    out
}

fn opcode_label(opcode: u8) -> String {
    match opcode {
        OP_0 => "OP_0".to_string(),
        OP_1NEGATE => "OP_1NEGATE".to_string(),
        OP_RESERVED => "OP_RESERVED".to_string(),
        OP_1..=OP_16 => format!("OP_{}", opcode - OP_1 + 1),
        0x61 => "OP_NOP".to_string(),
        0x62 => "OP_VER".to_string(),
        0x63 => "OP_IF".to_string(),
        0x64 => "OP_NOTIF".to_string(),
        0x65 => "OP_VERIF".to_string(),
        0x66 => "OP_VERNOTIF".to_string(),
        0x67 => "OP_ELSE".to_string(),
        0x68 => "OP_ENDIF".to_string(),
        0x69 => "OP_VERIFY".to_string(),
        0x6a => "OP_RETURN".to_string(),
        0x6b => "OP_TOALTSTACK".to_string(),
        0x6c => "OP_FROMALTSTACK".to_string(),
        0x6d => "OP_2DROP".to_string(),
        0x6e => "OP_2DUP".to_string(),
        0x6f => "OP_3DUP".to_string(),
        0x70 => "OP_2OVER".to_string(),
        0x71 => "OP_2ROT".to_string(),
        0x72 => "OP_2SWAP".to_string(),
        0x73 => "OP_IFDUP".to_string(),
        0x74 => "OP_DEPTH".to_string(),
        0x75 => "OP_DROP".to_string(),
        0x76 => "OP_DUP".to_string(),
        0x77 => "OP_NIP".to_string(),
        0x78 => "OP_OVER".to_string(),
        0x79 => "OP_PICK".to_string(),
        0x7a => "OP_ROLL".to_string(),
        0x7b => "OP_ROT".to_string(),
        0x7c => "OP_SWAP".to_string(),
        0x7d => "OP_TUCK".to_string(),
        0x7e => "OP_CAT".to_string(),
        0x7f => "OP_SUBSTR".to_string(),
        0x80 => "OP_LEFT".to_string(),
        0x81 => "OP_RIGHT".to_string(),
        0x82 => "OP_SIZE".to_string(),
        0x83 => "OP_INVERT".to_string(),
        0x84 => "OP_AND".to_string(),
        0x85 => "OP_OR".to_string(),
        0x86 => "OP_XOR".to_string(),
        0x87 => "OP_EQUAL".to_string(),
        0x88 => "OP_EQUALVERIFY".to_string(),
        0x89 => "OP_RESERVED1".to_string(),
        0x8a => "OP_RESERVED2".to_string(),
        0x8b => "OP_1ADD".to_string(),
        0x8c => "OP_1SUB".to_string(),
        0x8d => "OP_2MUL".to_string(),
        0x8e => "OP_2DIV".to_string(),
        0x8f => "OP_NEGATE".to_string(),
        0x90 => "OP_ABS".to_string(),
        0x91 => "OP_NOT".to_string(),
        0x92 => "OP_0NOTEQUAL".to_string(),
        0x93 => "OP_ADD".to_string(),
        0x94 => "OP_SUB".to_string(),
        0x95 => "OP_MUL".to_string(),
        0x96 => "OP_DIV".to_string(),
        0x97 => "OP_MOD".to_string(),
        0x98 => "OP_LSHIFT".to_string(),
        0x99 => "OP_RSHIFT".to_string(),
        0x9a => "OP_BOOLAND".to_string(),
        0x9b => "OP_BOOLOR".to_string(),
        0x9c => "OP_NUMEQUAL".to_string(),
        0x9d => "OP_NUMEQUALVERIFY".to_string(),
        0x9e => "OP_NUMNOTEQUAL".to_string(),
        0x9f => "OP_LESSTHAN".to_string(),
        0xa0 => "OP_GREATERTHAN".to_string(),
        0xa1 => "OP_LESSTHANOREQUAL".to_string(),
        0xa2 => "OP_GREATERTHANOREQUAL".to_string(),
        0xa3 => "OP_MIN".to_string(),
        0xa4 => "OP_MAX".to_string(),
        0xa5 => "OP_WITHIN".to_string(),
        0xa6 => "OP_RIPEMD160".to_string(),
        0xa7 => "OP_SHA1".to_string(),
        0xa8 => "OP_SHA256".to_string(),
        0xa9 => "OP_HASH160".to_string(),
        0xaa => "OP_HASH256".to_string(),
        0xab => "OP_CODESEPARATOR".to_string(),
        0xac => "OP_CHECKSIG".to_string(),
        0xad => "OP_CHECKSIGVERIFY".to_string(),
        0xae => "OP_CHECKMULTISIG".to_string(),
        0xaf => "OP_CHECKMULTISIGVERIFY".to_string(),
        0xb0 => "OP_NOP1".to_string(),
        0xb1 => "OP_CHECKLOCKTIMEVERIFY".to_string(),
        0xb2..=0xb9 => format!("OP_NOP{}", opcode - 0xb0 + 1),
        other => format!("OP_UNKNOWN(0x{other:02x})"),
    }
}

/// Checks strict BIP 66 DER ECDSA signature + trailing sighash byte format.
fn is_der_sig_with_sighash(sig: &[u8]) -> bool {
    if sig.len() < 9 || sig.len() > 73 {
        return false;
    }
    if sig[0] != 0x30 || sig[1] as usize != sig.len() - 3 || sig[2] != 0x02 {
        return false;
    }
    let len_r = sig[3] as usize;
    if len_r == 0 || 5 + len_r >= sig.len() {
        return false;
    }
    let len_s = sig[5 + len_r] as usize;
    if len_s == 0 || len_r + len_s + 7 != sig.len() {
        return false;
    }
    if (sig[4] & 0x80) != 0 || (len_r > 1 && sig[4] == 0x00 && (sig[5] & 0x80) == 0) {
        return false;
    }
    if sig[len_r + 4] != 0x02 {
        return false;
    }
    if (sig[len_r + 6] & 0x80) != 0 {
        return false;
    }
    !(len_s > 1 && sig[len_r + 6] == 0x00 && (sig[len_r + 7] & 0x80) == 0)
}

/// Formats a trailing ECDSA sighash flag byte into its canonical name.
pub fn format_sighash_byte(byte: u8) -> String {
    let raw = u32::from(byte);
    let anyone_can_pay = (raw & SIGHASH_ANYONECANPAY) != 0;
    let base = raw & !SIGHASH_ANYONECANPAY;
    let base_name = match base {
        SIGHASH_ALL => "SIGHASH_ALL",
        SIGHASH_NONE => "SIGHASH_NONE",
        SIGHASH_SINGLE => "SIGHASH_SINGLE",
        _ => return format!("UNKNOWN(0x{byte:02x})"),
    };
    if anyone_can_pay {
        format!("{base_name}|ANYONECANPAY")
    } else {
        base_name.to_string()
    }
}

/// Detects sighash flag bytes from DER signature pushes inside `script_sig`.
fn detect_sighash_types(script_sig: &[u8], is_p2sh_input: bool) -> Vec<String> {
    let Some(items) = parse_push_only_items(script_sig) else {
        return Vec::new();
    };
    let end = if is_p2sh_input && !items.is_empty() {
        items.len() - 1
    } else {
        items.len()
    };
    let mut detected = Vec::new();
    for item in &items[..end] {
        if is_der_sig_with_sighash(item) {
            if let Some(&ht) = item.last() {
                detected.push(format_sighash_byte(ht));
            }
        }
    }
    detected
}

// ---------------------------------------------------------------------------
// Hex & Prevout Override Parsing Helpers
// ---------------------------------------------------------------------------

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode_bounded(hex: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let trimmed = hex.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if !trimmed.len().is_multiple_of(2) {
        return Err("hex string must have an even number of characters".to_string());
    }
    let byte_len = trimmed.len() / 2;
    if byte_len > max_bytes {
        return Err(format!(
            "hex payload size {byte_len} bytes exceeds limit of {max_bytes} bytes"
        ));
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(byte_len);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = decode_nibble(pair[0])?;
        let lo = decode_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn decode_nibble(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(format!("invalid hex character '{}'", byte as char)),
    }
}

/// Strictly parses a 64-character display-order hex txid into internal `Hash256` byte order.
pub fn parse_strict_txid_hex(input: &str) -> Result<Hash256, String> {
    let trimmed = input.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid txid '{trimmed}' (expected 64 hex characters)"
        ));
    }
    hash256_from_hex(trimmed).map_err(|_| format!("invalid txid '{trimmed}'"))
}

/// Parses a CLI `--prevout` specification:
/// `<txid:vout:value_zat:script_pubkey_hex>` (or optionally `...:height:coinbase`).
pub fn parse_prevout_spec(spec: &str) -> Result<SimPrevoutOverride, String> {
    let parts: Vec<&str> = spec.trim().split(':').collect();
    if parts.len() != 4 && parts.len() != 6 {
        return Err(
            "invalid --prevout format (expected <txid:vout:value_zat:script_pubkey_hex>)"
                .to_string(),
        );
    }
    let txid = parse_strict_txid_hex(parts[0])?;
    let vout = parts[1]
        .parse::<u32>()
        .map_err(|_| format!("invalid prevout vout '{}'", parts[1]))?;
    let value = parts[2]
        .parse::<i64>()
        .map_err(|_| format!("invalid prevout value_zat '{}'", parts[2]))?;
    if !money_range(value) {
        return Err(format!(
            "prevout value_zat {value} out of valid money range"
        ));
    }
    let script_pubkey = hex_decode_bounded(parts[3], MAX_SCRIPT_SIZE)
        .map_err(|e| format!("invalid prevout script_pubkey_hex: {e}"))?;

    let (height, is_coinbase) = if parts.len() == 6 {
        let h = parts[4]
            .parse::<u32>()
            .map_err(|_| format!("invalid prevout height '{}'", parts[4]))?;
        let cb = match parts[5].to_ascii_lowercase().as_str() {
            "true" | "1" | "coinbase" => true,
            "false" | "0" | "normal" => false,
            other => {
                return Err(format!(
                    "invalid prevout coinbase flag '{other}' (expected true|false)"
                ))
            }
        };
        (Some(h), cb)
    } else {
        (None, false)
    };

    Ok(SimPrevoutOverride {
        txid,
        vout,
        value,
        script_pubkey,
        height,
        is_coinbase,
    })
}

// ---------------------------------------------------------------------------
// Read-Only Prevout & Chain Lookup Abstraction
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ResolvedPrevout {
    source: PrevoutSource,
    value: i64,
    script_pubkey: Vec<u8>,
    height: Option<u32>,
    is_coinbase: bool,
}

trait ReadOnlyStateView {
    fn tip_height_and_time(&self) -> Result<Option<(i32, Option<i64>)>, TxSimError>;
    fn confirmed_utxo(&self, outpoint: &OutPoint) -> Result<Option<ResolvedPrevout>, TxSimError>;
    fn validate_fluxnode_tx(
        &self,
        tx: &Transaction,
        txid: &Hash256,
        next_height: i32,
        chain_params: &ChainParams,
    ) -> Result<(), String>;
    fn check_shielded_anchors_and_nullifiers(
        &self,
        tx: &Transaction,
    ) -> Result<Vec<String>, TxSimError>;
}

struct ChainStateView<'a, S: KeyValueStore> {
    chainstate: &'a ChainState<S>,
}

impl<S: KeyValueStore> ReadOnlyStateView for ChainStateView<'_, S> {
    fn tip_height_and_time(&self) -> Result<Option<(i32, Option<i64>)>, TxSimError> {
        let Some(tip) = self
            .chainstate
            .best_block()
            .map_err(|err| TxSimError::Storage(err.to_string()))?
        else {
            return Ok(None);
        };
        let tip_time = self
            .chainstate
            .header_entry(&tip.hash)
            .map_err(|err| TxSimError::Storage(err.to_string()))?
            .map(|h| i64::from(h.time));
        Ok(Some((tip.height, tip_time)))
    }

    fn confirmed_utxo(&self, outpoint: &OutPoint) -> Result<Option<ResolvedPrevout>, TxSimError> {
        let Some(entry) = self
            .chainstate
            .utxo_entry(outpoint)
            .map_err(|err| TxSimError::Storage(err.to_string()))?
        else {
            return Ok(None);
        };
        Ok(Some(ResolvedPrevout {
            source: PrevoutSource::Confirmed,
            value: entry.value,
            script_pubkey: entry.script_pubkey,
            height: Some(entry.height),
            is_coinbase: entry.is_coinbase,
        }))
    }

    fn validate_fluxnode_tx(
        &self,
        tx: &Transaction,
        txid: &Hash256,
        next_height: i32,
        chain_params: &ChainParams,
    ) -> Result<(), String> {
        self.chainstate
            .validate_fluxnode_tx_for_mempool(tx, txid, next_height, chain_params)
            .map_err(|err| err.to_string())
    }

    fn check_shielded_anchors_and_nullifiers(
        &self,
        tx: &Transaction,
    ) -> Result<Vec<String>, TxSimError> {
        let mut errors = Vec::new();
        for (idx, js) in tx.join_splits.iter().enumerate() {
            let exists = self
                .chainstate
                .sprout_anchor_exists(&js.anchor)
                .map_err(|err| TxSimError::Storage(err.to_string()))?;
            if !exists {
                errors.push(format!(
                    "joinsplit {idx}: sprout anchor not found in chainstate"
                ));
            }
            for nf in &js.nullifiers {
                let spent = self
                    .chainstate
                    .sprout_nullifier_spent(nf)
                    .map_err(|err| TxSimError::Storage(err.to_string()))?;
                if spent {
                    errors.push(format!(
                        "joinsplit {idx}: sprout nullifier {} already spent",
                        hash256_to_hex(nf)
                    ));
                }
            }
        }
        for (idx, spend) in tx.shielded_spends.iter().enumerate() {
            let exists = self
                .chainstate
                .sapling_anchor_exists(&spend.anchor)
                .map_err(|err| TxSimError::Storage(err.to_string()))?;
            if !exists {
                errors.push(format!(
                    "shielded spend {idx}: sapling anchor not found in chainstate"
                ));
            }
            let spent = self
                .chainstate
                .sapling_nullifier_spent(&spend.nullifier)
                .map_err(|err| TxSimError::Storage(err.to_string()))?;
            if spent {
                errors.push(format!(
                    "shielded spend {idx}: sapling nullifier {} already spent",
                    hash256_to_hex(&spend.nullifier)
                ));
            }
        }
        Ok(errors)
    }
}

struct OfflineStateView;

impl ReadOnlyStateView for OfflineStateView {
    fn tip_height_and_time(&self) -> Result<Option<(i32, Option<i64>)>, TxSimError> {
        Ok(None)
    }

    fn confirmed_utxo(&self, _outpoint: &OutPoint) -> Result<Option<ResolvedPrevout>, TxSimError> {
        Ok(None)
    }

    fn validate_fluxnode_tx(
        &self,
        _tx: &Transaction,
        _txid: &Hash256,
        _next_height: i32,
        _chain_params: &ChainParams,
    ) -> Result<(), String> {
        Ok(())
    }

    fn check_shielded_anchors_and_nullifiers(
        &self,
        _tx: &Transaction,
    ) -> Result<Vec<String>, TxSimError> {
        Ok(Vec::new())
    }
}

/// Minimal, lock-free snapshot of mempool facts relevant to simulating a single transaction.
///
/// Captured under a brief mempool lock so script VM and shielded proof verification run
/// without holding the global mempool mutex.
#[derive(Clone, Debug, Default)]
pub struct SimMempoolSnapshot {
    pub already_in_mempool: bool,
    pub prevouts: HashMap<OutPoint, MempoolPrevout>,
    /// Conflicting mempool spender `(conflict_txid, is_replaceable)` keyed by spent `OutPoint`.
    pub input_conflicts: HashMap<OutPoint, (Hash256, bool)>,
    pub sprout_nullifier_conflicts: HashMap<Hash256, Hash256>,
    pub sapling_nullifier_conflicts: HashMap<Hash256, Hash256>,
}

impl SimMempoolSnapshot {
    /// Captures only the mempool prevouts, existence, and conflict entries referenced by `tx`.
    pub fn from_mempool(mempool: &Mempool, tx: &Transaction, txid: &Hash256) -> Self {
        let already_in_mempool = mempool.contains(txid);
        let mut prevouts = HashMap::new();
        let mut input_conflicts = HashMap::new();
        for input in &tx.vin {
            if !prevouts.contains_key(&input.prevout) {
                if let Some(prev) = mempool.prevout(&input.prevout) {
                    prevouts.insert(input.prevout.clone(), prev);
                }
            }
            if !input_conflicts.contains_key(&input.prevout) {
                if let Some(conflict_txid) = mempool.spender(&input.prevout) {
                    if conflict_txid != *txid {
                        let replaceable = mempool.is_replaceable(&conflict_txid);
                        input_conflicts.insert(input.prevout.clone(), (conflict_txid, replaceable));
                    }
                }
            }
        }
        let mut sprout_nullifier_conflicts = HashMap::new();
        for js in &tx.join_splits {
            for nf in &js.nullifiers {
                if !sprout_nullifier_conflicts.contains_key(nf) {
                    if let Some(conflict) = mempool.sprout_nullifier_spender(nf) {
                        if conflict != *txid {
                            sprout_nullifier_conflicts.insert(*nf, conflict);
                        }
                    }
                }
            }
        }
        let mut sapling_nullifier_conflicts = HashMap::new();
        for spend in &tx.shielded_spends {
            if let std::collections::hash_map::Entry::Vacant(slot) =
                sapling_nullifier_conflicts.entry(spend.nullifier)
            {
                if let Some(conflict) = mempool.sapling_nullifier_spender(&spend.nullifier) {
                    if conflict != *txid {
                        slot.insert(conflict);
                    }
                }
            }
        }
        Self {
            already_in_mempool,
            prevouts,
            input_conflicts,
            sprout_nullifier_conflicts,
            sapling_nullifier_conflicts,
        }
    }
}

/// Decodes a raw transaction hex payload within `MAX_SIM_RAW_TX_BYTES` without holding
/// chainstate or mempool locks.
pub fn decode_sim_transaction(
    raw_tx_hex: &str,
) -> Result<(Transaction, Hash256, usize), TxSimError> {
    let trimmed = raw_tx_hex.trim();
    if trimmed.is_empty() {
        return Err(TxSimError::InvalidHex("empty transaction hex".to_string()));
    }
    let raw = hex_decode_bounded(trimmed, MAX_SIM_RAW_TX_BYTES).map_err(TxSimError::InvalidHex)?;
    let tx = Transaction::consensus_decode(&raw)
        .map_err(|err| TxSimError::DecodeFailed(err.to_string()))?;
    let txid = tx
        .txid()
        .map_err(|err| TxSimError::DecodeFailed(err.to_string()))?;
    Ok((tx, txid, raw.len()))
}

// ---------------------------------------------------------------------------
// Core Dry-Run Simulation Engine
// ---------------------------------------------------------------------------

/// Runs a 100% read-only consensus VM and mempool policy dry-run simulation for `raw_tx_hex`
/// against `chainstate`, optional `mempool`, and optional explicit `override_prevouts`.
pub fn simulate_transaction<S: KeyValueStore>(
    raw_tx_hex: &str,
    chainstate: &ChainState<S>,
    mempool: Option<&Mempool>,
    chain_params: &ChainParams,
    policy: &MempoolPolicy,
    override_prevouts: &[SimPrevoutOverride],
) -> Result<SimulationReport, TxSimError> {
    simulate_transaction_with_options(
        raw_tx_hex,
        chainstate,
        mempool,
        chain_params,
        policy,
        override_prevouts,
        &SimOptions::default(),
    )
}

/// Runs a 100% read-only dry-run simulation with explicit `SimOptions`.
pub fn simulate_transaction_with_options<S: KeyValueStore>(
    raw_tx_hex: &str,
    chainstate: &ChainState<S>,
    mempool: Option<&Mempool>,
    chain_params: &ChainParams,
    policy: &MempoolPolicy,
    override_prevouts: &[SimPrevoutOverride],
    options: &SimOptions,
) -> Result<SimulationReport, TxSimError> {
    let (tx, txid, size_bytes) = decode_sim_transaction(raw_tx_hex)?;
    let snapshot = mempool.map(|mp| SimMempoolSnapshot::from_mempool(mp, &tx, &txid));
    simulate_decoded_transaction_with_options(
        &tx,
        txid,
        size_bytes,
        chainstate,
        snapshot.as_ref(),
        chain_params,
        policy,
        override_prevouts,
        options,
    )
}

/// Runs a 100% read-only dry-run simulation on an already-decoded transaction using a
/// pre-captured [`SimMempoolSnapshot`] so callers do not hold the mempool mutex across
/// script VM or shielded proof verification.
#[allow(clippy::too_many_arguments)]
pub fn simulate_decoded_transaction_with_options<S: KeyValueStore>(
    tx: &Transaction,
    txid: Hash256,
    size_bytes: usize,
    chainstate: &ChainState<S>,
    mempool_snapshot: Option<&SimMempoolSnapshot>,
    chain_params: &ChainParams,
    policy: &MempoolPolicy,
    override_prevouts: &[SimPrevoutOverride],
    options: &SimOptions,
) -> Result<SimulationReport, TxSimError> {
    let view = ChainStateView { chainstate };
    simulate_with_view(
        tx,
        txid,
        size_bytes,
        &view,
        mempool_snapshot,
        chain_params,
        policy,
        override_prevouts,
        options,
        false,
    )
}

/// Runs a completely local, offline dry-run simulation without opening any database or daemon.
pub fn simulate_transaction_offline(
    raw_tx_hex: &str,
    chain_params: &ChainParams,
    policy: &MempoolPolicy,
    override_prevouts: &[SimPrevoutOverride],
    tip_height_override: Option<i32>,
    tip_time_override: Option<i64>,
) -> Result<SimulationReport, TxSimError> {
    let (tx, txid, size_bytes) = decode_sim_transaction(raw_tx_hex)?;
    let default_tip_height = match chain_params.network {
        Network::Mainnet | Network::Testnet => {
            let pon_h =
                chain_params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
            if pon_h > 0 {
                pon_h
            } else {
                0
            }
        }
        Network::Regtest => 0,
    };
    let options = SimOptions {
        tip_height_override: Some(tip_height_override.unwrap_or(default_tip_height)),
        tip_time_override: Some(tip_time_override.unwrap_or_else(now_unix_secs)),
        check_shielded: false,
        shielded_params: None,
    };
    simulate_with_view(
        &tx,
        txid,
        size_bytes,
        &OfflineStateView,
        None,
        chain_params,
        policy,
        override_prevouts,
        &options,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn simulate_with_view<V: ReadOnlyStateView>(
    tx: &Transaction,
    txid: Hash256,
    size_bytes: usize,
    view: &V,
    mempool: Option<&SimMempoolSnapshot>,
    chain_params: &ChainParams,
    policy: &MempoolPolicy,
    override_prevouts: &[SimPrevoutOverride],
    options: &SimOptions,
    is_offline: bool,
) -> Result<SimulationReport, TxSimError> {
    let txid_hex = hash256_to_hex(&txid);

    let (chain_tip_height, chain_tip_time) = match view.tip_height_and_time()? {
        Some((h, t)) => (h, t),
        None => (0, None),
    };
    let tip_height = options.tip_height_override.unwrap_or(chain_tip_height);
    let next_height = tip_height.saturating_add(1);
    let tip_time = options
        .tip_time_override
        .or(chain_tip_time)
        .unwrap_or_else(now_unix_secs);

    let branch_id = current_epoch_branch_id(next_height, &chain_params.consensus.upgrades);
    let sapling_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Acadia,
    );
    let flux_rebrand_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Flux,
    );

    let locktime_ready = is_final_tx(tx, next_height, tip_time);

    let mut consensus_valid = true;
    let mut standard_valid = true;
    let mut warnings: Vec<String> = Vec::new();
    let mut rejections: Vec<String> = Vec::new();

    let is_fluxnode =
        tx.version == FLUXNODE_TX_VERSION || tx.version == FLUXNODE_TX_UPGRADEABLE_VERSION;
    let is_coinbase = tx.vin.len() == 1 && tx.vin[0].prevout == OutPoint::null();
    let has_joinsplit = !tx.join_splits.is_empty();
    let has_spends = !tx.shielded_spends.is_empty();
    let has_outputs = !tx.shielded_outputs.is_empty();
    let has_shielded = has_joinsplit || has_spends || has_outputs;

    // 1. Structural & consensus transaction-level rules
    if !locktime_ready {
        consensus_valid = false;
        standard_valid = false;
        let lock_kind = if tx.lock_time < 500_000_000 {
            format!(
                "block height {} (next height is {next_height})",
                tx.lock_time
            )
        } else {
            format!("timestamp {} (tip time is {tip_time})", tx.lock_time)
        };
        warnings.push(format!("non-final nLockTime: requires {lock_kind}"));
        rejections.push(format!("transaction is not final: locktime {lock_kind}"));
    }

    if !sapling_active && size_bytes > MAX_TX_SIZE_BEFORE_SAPLING as usize {
        consensus_valid = false;
        standard_valid = false;
        rejections.push(format!(
            "oversized transaction: {size_bytes} bytes exceeds pre-Sapling limit {MAX_TX_SIZE_BEFORE_SAPLING}"
        ));
    } else if size_bytes > MAX_TX_SIZE_AFTER_SAPLING as usize {
        consensus_valid = false;
        standard_valid = false;
        rejections.push(format!(
            "oversized transaction: {size_bytes} bytes exceeds consensus limit {MAX_TX_SIZE_AFTER_SAPLING}"
        ));
    }

    if is_coinbase {
        consensus_valid = false;
        standard_valid = false;
        rejections.push("coinbase transaction cannot be accepted to mempool".to_string());
    } else if tx.vin.iter().any(|input| input.prevout == OutPoint::null()) {
        consensus_valid = false;
        standard_valid = false;
        rejections.push("non-coinbase transaction cannot contain a null prevout".to_string());
    }

    if !is_fluxnode {
        check_regular_tx_consensus_header(
            tx,
            next_height,
            sapling_active,
            flux_rebrand_active,
            &mut consensus_valid,
            &mut standard_valid,
            &mut rejections,
        );
    } else {
        check_fluxnode_tx_rules(
            tx,
            &txid,
            next_height,
            chain_params,
            view,
            is_offline,
            &mut consensus_valid,
            &mut standard_valid,
            &mut warnings,
            &mut rejections,
        );
    }

    if tx.expiry_height > 0 && sapling_active && !is_coinbase {
        let next_height_u32 = u32::try_from(next_height.max(0)).unwrap_or(0);
        if next_height_u32 > tx.expiry_height {
            consensus_valid = false;
            standard_valid = false;
            rejections.push(format!(
                "transaction expired: expiry_height {} < next height {next_height_u32}",
                tx.expiry_height
            ));
        } else {
            let min_expiry = next_height_u32.saturating_add(TX_EXPIRING_SOON_THRESHOLD);
            if min_expiry > tx.expiry_height {
                standard_valid = false;
                let msg = format!(
                    "tx-expiring-soon: expiry_height {} must be at least {min_expiry}",
                    tx.expiry_height
                );
                warnings.push(msg.clone());
                rejections.push(msg);
            }
        }
    }

    if let Some(mp) = mempool {
        if mp.already_in_mempool {
            warnings.push("transaction is already present in the local mempool".to_string());
        }
    }

    // 2. Build override prevout lookup map
    let mut override_map: HashMap<OutPoint, &SimPrevoutOverride> =
        HashMap::with_capacity(override_prevouts.len());
    for ov in override_prevouts {
        override_map.insert(
            OutPoint {
                hash: ov.txid,
                index: ov.vout,
            },
            ov,
        );
    }

    // 3. Inspect every input: prevout resolution, script classification, disassembly, real VM execution
    let precomputed = if tx.f_overwintered {
        PrecomputedTransactionData::new(tx).ok()
    } else {
        None
    };

    let mut seen_inputs: HashSet<(Hash256, u32)> = HashSet::with_capacity(tx.vin.len());
    let mut input_traces: Vec<SimInputTrace> = Vec::with_capacity(tx.vin.len());
    let mut transparent_in: i64 = 0;
    let mut transparent_in_overflow = false;
    let mut any_missing_prevout = false;
    let mut total_sigops: u32 = 0;

    for (idx, input) in tx.vin.iter().enumerate() {
        let prev_txid_hex = hash256_to_hex(&input.prevout.hash);
        let duplicate_input = !seen_inputs.insert((input.prevout.hash, input.prevout.index));
        if duplicate_input {
            consensus_valid = false;
            standard_valid = false;
            rejections.push(format!(
                "duplicate input at index {idx}: {prev_txid_hex}:{}",
                input.prevout.index
            ));
        }

        let resolved: Option<ResolvedPrevout> = if let Some(ov) = override_map.get(&input.prevout) {
            Some(ResolvedPrevout {
                source: PrevoutSource::Override,
                value: ov.value,
                script_pubkey: ov.script_pubkey.clone(),
                height: ov.height,
                is_coinbase: ov.is_coinbase,
            })
        } else if let Some(confirmed) = view.confirmed_utxo(&input.prevout)? {
            Some(confirmed)
        } else {
            mempool
                .and_then(|mp| mp.prevouts.get(&input.prevout))
                .map(|mp_prev| ResolvedPrevout {
                    source: PrevoutSource::Mempool,
                    value: mp_prev.value,
                    script_pubkey: mp_prev.script_pubkey.clone(),
                    height: None,
                    is_coinbase: false,
                })
        };

        if let Some(mp) = mempool {
            if !override_map.contains_key(&input.prevout) {
                if let Some(&(conflict_txid, conflict_replaceable)) =
                    mp.input_conflicts.get(&input.prevout)
                {
                    let conflict_hex = hash256_to_hex(&conflict_txid);
                    if signals_opt_in_rbf(tx) && conflict_replaceable {
                        warnings.push(format!(
                            "input {idx} conflicts with replaceable mempool tx {conflict_hex} (BIP 125 RBF candidate)"
                        ));
                    } else {
                        standard_valid = false;
                        rejections.push(format!(
                            "input {idx} conflicts with mempool tx {conflict_hex}"
                        ));
                    }
                }
            }
        }

        let script_sig_bytes = input.script_sig.len();
        let script_sig_push_only = is_push_only(&input.script_sig);
        let script_sig_hex = hex_encode(&input.script_sig);
        let script_sig_asm = disassemble_script(&input.script_sig);
        let legacy_in_sigops =
            u32::try_from(script_sigop_count(&input.script_sig, false)).unwrap_or(u32::MAX);

        if policy.require_standard {
            if script_sig_bytes > policy.max_scriptsig_size {
                standard_valid = false;
                rejections.push(format!(
                    "input {idx}: scriptSig size {script_sig_bytes} exceeds standard limit {}",
                    policy.max_scriptsig_size
                ));
            }
            if !script_sig_push_only {
                standard_valid = false;
                rejections.push(format!("input {idx}: scriptSig is not push-only"));
            }
        }

        match resolved {
            None => {
                any_missing_prevout = true;
                consensus_valid = false;
                standard_valid = false;
                rejections.push(format!(
                    "input {idx}: missing prevout {prev_txid_hex}:{}",
                    input.prevout.index
                ));
                total_sigops = total_sigops.saturating_add(legacy_in_sigops);
                let sighash_types = detect_sighash_types(&input.script_sig, false);
                let sighash_type = sighash_types.first().cloned();
                input_traces.push(SimInputTrace {
                    index: idx,
                    prevout_txid: prev_txid_hex,
                    prevout_vout: input.prevout.index,
                    sequence: input.sequence,
                    prevout_source: PrevoutSource::Missing,
                    prevout_height: None,
                    is_coinbase: false,
                    coinbase_confirmations: None,
                    coinbase_mature: None,
                    value_zat: None,
                    address: None,
                    script_type: ScriptKind::Custom,
                    multisig_policy: None,
                    script_pubkey_hex: None,
                    script_pubkey_asm: None,
                    script_sig_hex,
                    script_sig_asm,
                    script_sig_bytes,
                    script_sig_push_only,
                    redeem_script_hex: None,
                    redeem_script_asm: None,
                    redeem_script_bytes: None,
                    sighash_type,
                    sighash_types,
                    sigops: legacy_in_sigops,
                    vm_status: "SKIPPED".to_string(),
                    standard_script_valid: None,
                    consensus_script_valid: None,
                    vm_error: Some("missing prevout".to_string()),
                    duplicate_input,
                });
            }
            Some(prev) => {
                if prev.source == PrevoutSource::Mempool {
                    warnings.push(format!(
                        "input {idx} spends unconfirmed mempool output {prev_txid_hex}:{}",
                        input.prevout.index
                    ));
                }

                if !money_range(prev.value) {
                    consensus_valid = false;
                    standard_valid = false;
                    rejections.push(format!(
                        "input {idx}: prevout value {} out of range",
                        prev.value
                    ));
                } else {
                    match transparent_in.checked_add(prev.value) {
                        Some(sum) if money_range(sum) => transparent_in = sum,
                        _ => {
                            transparent_in_overflow = true;
                            consensus_valid = false;
                            standard_valid = false;
                            rejections
                                .push("total transparent input value out of range".to_string());
                        }
                    }
                }

                // Coinbase maturity & pre-Flux shielded coinbase protection rules
                let (coinbase_confirmations, coinbase_mature) = if prev.is_coinbase {
                    let prev_h = prev.height.unwrap_or(0);
                    let confs = i64::from(next_height).saturating_sub(i64::from(prev_h));
                    let mature = confs >= i64::from(COINBASE_MATURITY);
                    if !mature {
                        consensus_valid = false;
                        standard_valid = false;
                        rejections.push(format!(
                            "input {idx}: premature spend of coinbase (confirmations {confs} < required {COINBASE_MATURITY})"
                        ));
                    }
                    if chain_params.consensus.coinbase_must_be_protected
                        && !flux_rebrand_active
                        && !tx.vout.is_empty()
                    {
                        consensus_valid = false;
                        standard_valid = false;
                        rejections.push(format!(
                            "input {idx}: coinbase spend has transparent outputs before Flux upgrade"
                        ));
                    }
                    (Some(confs), Some(mature))
                } else {
                    (None, None)
                };

                let prev_is_p2sh = is_p2sh(&prev.script_pubkey);
                let redeem_script = if prev_is_p2sh {
                    extract_p2sh_redeem_script(&input.script_sig)
                } else {
                    None
                };

                let p2sh_sigops = if prev_is_p2sh {
                    u32::try_from(p2sh_sigop_count(&prev.script_pubkey, &input.script_sig))
                        .unwrap_or(u32::MAX)
                } else {
                    0
                };
                let input_sigops = legacy_in_sigops.saturating_add(p2sh_sigops);
                total_sigops = total_sigops.saturating_add(input_sigops);

                // Standard input checks matching mempool::enforce_standard_inputs
                let prev_std_type = classify_script_pubkey(&prev.script_pubkey);
                let push_items = parse_push_only_items(&input.script_sig);
                if prev_is_p2sh {
                    if let Some(ref redeem) = redeem_script {
                        if redeem.len() > MAX_SCRIPT_ELEMENT_SIZE {
                            consensus_valid = false;
                            standard_valid = false;
                            rejections.push(format!(
                                "input {idx}: P2SH redeemScript size {} exceeds {MAX_SCRIPT_ELEMENT_SIZE}-byte limit",
                                redeem.len()
                            ));
                        }
                        if policy.require_standard && p2sh_sigops > policy.max_p2sh_sigops {
                            standard_valid = false;
                            rejections.push(format!(
                                "input {idx}: P2SH redeemScript sigops {p2sh_sigops} exceeds standard limit {}",
                                policy.max_p2sh_sigops
                            ));
                        }
                    } else if policy.require_standard {
                        standard_valid = false;
                        rejections
                            .push(format!("input {idx}: missing or invalid P2SH redeemScript"));
                    }
                } else if policy.require_standard {
                    match prev_std_type {
                        ScriptType::P2Pkh => {
                            if push_items.as_ref().is_none_or(|s| s.len() != 2) {
                                standard_valid = false;
                                rejections.push(format!(
                                    "input {idx}: non-standard P2PKH scriptSig argument count"
                                ));
                            }
                        }
                        ScriptType::P2Pk => {
                            if push_items.as_ref().is_none_or(|s| s.len() != 1) {
                                standard_valid = false;
                                rejections.push(format!(
                                    "input {idx}: non-standard P2PK scriptSig argument count"
                                ));
                            }
                        }
                        ScriptType::P2Sh => {}
                        ScriptType::P2Wpkh | ScriptType::P2Wsh | ScriptType::Unknown => {
                            standard_valid = false;
                            rejections
                                .push(format!("input {idx}: non-standard prevout scriptPubKey"));
                        }
                    }
                }

                let script_type =
                    classify_script_type(&prev.script_pubkey, redeem_script.as_deref());
                let multisig_policy = match script_type {
                    ScriptKind::Multisig => redeem_script
                        .as_deref()
                        .and_then(parse_multisig_script)
                        .or_else(|| parse_multisig_script(&prev.script_pubkey))
                        .map(|(m, n)| format!("{m}-of-{n}")),
                    ScriptKind::Ssp2of2Multisig | ScriptKind::PqMultisigVault2of2 => {
                        Some("2-of-2".to_string())
                    }
                    _ => None,
                };

                let sighash_types = detect_sighash_types(&input.script_sig, prev_is_p2sh);
                let sighash_type = sighash_types.first().cloned();

                // Execute REAL consensus script interpreter!
                let std_res = verify_script_with_precomputed(
                    &input.script_sig,
                    &prev.script_pubkey,
                    tx,
                    idx,
                    prev.value,
                    STANDARD_SCRIPT_VERIFY_FLAGS,
                    branch_id,
                    precomputed.as_ref(),
                );

                let (vm_status, std_ok, cons_ok, vm_error) = match std_res {
                    Ok(()) => ("PASS".to_string(), true, true, None),
                    Err(std_err) => {
                        let block_res = verify_script_with_precomputed(
                            &input.script_sig,
                            &prev.script_pubkey,
                            tx,
                            idx,
                            prev.value,
                            BLOCK_SCRIPT_VERIFY_FLAGS,
                            branch_id,
                            precomputed.as_ref(),
                        );
                        let err_msg = format!("{std_err:?}: {std_err}");
                        match block_res {
                            Ok(()) => {
                                standard_valid = false;
                                if policy.require_standard {
                                    rejections.push(format!(
                                        "input {idx}: script VM failed standard flags: {err_msg}"
                                    ));
                                } else {
                                    warnings.push(format!(
                                        "input {idx}: passes consensus script flags but fails standard flags: {err_msg}"
                                    ));
                                }
                                ("FAIL".to_string(), false, true, Some(err_msg))
                            }
                            Err(block_err) => {
                                consensus_valid = false;
                                standard_valid = false;
                                let block_msg = format!("{block_err:?}: {block_err}");
                                rejections
                                    .push(format!("input {idx}: script VM failed: {err_msg}"));
                                let combined = if err_msg == block_msg {
                                    err_msg
                                } else {
                                    format!("{err_msg} (consensus: {block_msg})")
                                };
                                ("FAIL".to_string(), false, false, Some(combined))
                            }
                        }
                    }
                };

                let address = script_pubkey_to_address(&prev.script_pubkey, chain_params.network);
                let script_pubkey_hex = Some(hex_encode(&prev.script_pubkey));
                let script_pubkey_asm = Some(disassemble_script(&prev.script_pubkey));
                let (redeem_script_hex, redeem_script_asm, redeem_script_bytes) =
                    match redeem_script {
                        Some(ref r) => (
                            Some(hex_encode(r)),
                            Some(disassemble_script(r)),
                            Some(r.len()),
                        ),
                        None => (None, None, None),
                    };

                input_traces.push(SimInputTrace {
                    index: idx,
                    prevout_txid: prev_txid_hex,
                    prevout_vout: input.prevout.index,
                    sequence: input.sequence,
                    prevout_source: prev.source,
                    prevout_height: prev.height,
                    is_coinbase: prev.is_coinbase,
                    coinbase_confirmations,
                    coinbase_mature,
                    value_zat: Some(prev.value),
                    address,
                    script_type,
                    multisig_policy,
                    script_pubkey_hex,
                    script_pubkey_asm,
                    script_sig_hex,
                    script_sig_asm,
                    script_sig_bytes,
                    script_sig_push_only,
                    redeem_script_hex,
                    redeem_script_asm,
                    redeem_script_bytes,
                    sighash_type,
                    sighash_types,
                    sigops: input_sigops,
                    vm_status,
                    standard_script_valid: Some(std_ok),
                    consensus_script_valid: Some(cons_ok),
                    vm_error,
                    duplicate_input,
                });
            }
        }
    }

    // 4. Inspect every output: address, value, script type, dust, OP_RETURN, sigops
    let warn_dust_rate = policy
        .min_relay_fee_per_kb
        .max(REFERENCE_DUST_RELAY_FEE_PER_KB);
    let mut output_traces: Vec<SimOutputTrace> = Vec::with_capacity(tx.vout.len());
    let mut transparent_out: i64 = 0;
    let mut op_return_count: usize = 0;

    for (idx, output) in tx.vout.iter().enumerate() {
        let out_sigops =
            u32::try_from(script_sigop_count(&output.script_pubkey, false)).unwrap_or(u32::MAX);
        total_sigops = total_sigops.saturating_add(out_sigops);

        if output.value < 0 || output.value > MAX_MONEY {
            consensus_valid = false;
            standard_valid = false;
            rejections.push(format!(
                "output {idx}: value {} zat out of valid money range",
                output.value
            ));
        } else {
            match transparent_out.checked_add(output.value) {
                Some(sum) if money_range(sum) => transparent_out = sum,
                _ => {
                    consensus_valid = false;
                    standard_valid = false;
                    rejections.push("total output value out of valid money range".to_string());
                }
            }
        }

        let is_op_ret = output.script_pubkey.first().copied() == Some(OP_RETURN);
        let is_std_op_ret =
            is_standard_op_return(&output.script_pubkey, policy.max_op_return_bytes);
        if is_op_ret {
            op_return_count += 1;
        }

        let script_type = classify_script_type(&output.script_pubkey, None);
        let multisig_policy = if script_type == ScriptKind::Multisig {
            parse_multisig_script(&output.script_pubkey).map(|(m, n)| format!("{m}-of-{n}"))
        } else {
            None
        };
        let address = script_pubkey_to_address(&output.script_pubkey, chain_params.network);

        let threshold_zat = dust_threshold(&output.script_pubkey, warn_dust_rate);
        let output_is_dust = is_dust(output.value, &output.script_pubkey, warn_dust_rate);
        if output_is_dust {
            warnings.push(format!(
                "output {idx} is dust ({} zat < {} zat threshold)",
                output.value,
                threshold_zat.unwrap_or(0)
            ));
        }

        if policy.require_standard {
            if is_op_ret {
                if !is_std_op_ret {
                    standard_valid = false;
                    rejections.push(format!(
                        "output {idx}: non-standard OP_RETURN exceeds {} byte payload limit",
                        policy.max_op_return_bytes
                    ));
                }
            } else {
                match classify_script_pubkey(&output.script_pubkey) {
                    ScriptType::P2Pk | ScriptType::P2Pkh | ScriptType::P2Sh => {}
                    ScriptType::P2Wpkh | ScriptType::P2Wsh => {
                        standard_valid = false;
                        rejections.push(format!(
                            "output {idx}: witness program outputs are non-standard on Flux"
                        ));
                    }
                    ScriptType::Unknown => {
                        standard_valid = false;
                        rejections.push(format!("output {idx}: non-standard scriptPubKey"));
                    }
                }
                if is_dust(
                    output.value,
                    &output.script_pubkey,
                    policy.min_relay_fee_per_kb,
                ) {
                    standard_valid = false;
                    rejections.push(format!(
                        "output {idx}: non-standard dust output ({} zat)",
                        output.value
                    ));
                }
            }
        }

        output_traces.push(SimOutputTrace {
            index: idx,
            value_zat: output.value,
            address,
            script_type,
            multisig_policy,
            script_pubkey_hex: hex_encode(&output.script_pubkey),
            script_pubkey_asm: disassemble_script(&output.script_pubkey),
            is_dust: output_is_dust,
            dust_threshold_zat: threshold_zat,
            is_op_return: is_op_ret,
            sigops: out_sigops,
        });
    }

    if policy.require_standard && op_return_count > 1 {
        standard_valid = false;
        rejections.push(format!(
            "multi-op-return: transaction has {op_return_count} OP_RETURN outputs (max 1)"
        ));
    }

    // 5. SigOp caps (consensus 20,000 and standardness 4,000)
    if total_sigops > MAX_BLOCK_SIGOPS {
        consensus_valid = false;
        standard_valid = false;
        rejections.push(format!(
            "bad-txns-too-many-sigops: {total_sigops} exceeds consensus block limit {MAX_BLOCK_SIGOPS}"
        ));
    } else if total_sigops > policy.max_standard_tx_sigops {
        standard_valid = false;
        rejections.push(format!(
            "bad-txns-too-many-sigops: {total_sigops} exceeds standard cap {}",
            policy.max_standard_tx_sigops
        ));
    }

    // 6. Shielded value accounting & state checks
    let (shielded_in, shielded_out) = compute_shielded_values(
        tx,
        is_fluxnode,
        &mut consensus_valid,
        &mut standard_valid,
        &mut rejections,
    );

    if has_shielded {
        check_shielded_duplicate_nullifiers(
            tx,
            mempool,
            &mut consensus_valid,
            &mut standard_valid,
            &mut rejections,
        );
        if !is_offline {
            for err in view.check_shielded_anchors_and_nullifiers(tx)? {
                consensus_valid = false;
                standard_valid = false;
                rejections.push(err);
            }
        } else {
            warnings.push(
                "offline mode: shielded anchor existence and nullifier double-spend checks were skipped"
                    .to_string(),
            );
        }

        if options.check_shielded {
            match options.shielded_params.as_ref() {
                Some(params) => {
                    if let Err(err) = verify_transaction(tx, branch_id, params) {
                        consensus_valid = false;
                        standard_valid = false;
                        rejections.push(format!("shielded verification failed: {err}"));
                    }
                }
                None => {
                    warnings.push(
                        "shielded proofs not verified (shielded parameters not loaded)".to_string(),
                    );
                }
            }
        } else {
            warnings
                .push("shielded Groth16 proof verification skipped in dry-run options".to_string());
        }
    }

    // 7. Economics: total_in, total_out, fee, fee rate, excessive-fee & min-relay-fee checks
    let total_out_zat = transparent_out.saturating_add(shielded_out);
    if !money_range(total_out_zat) {
        consensus_valid = false;
        standard_valid = false;
        rejections.push("total output value out of valid money range".to_string());
    }

    let (total_in_zat, fee_zat, fee_rate_sat_per_byte) = if any_missing_prevout
        || transparent_in_overflow
    {
        (None, None, None)
    } else if let Some(total_in) = transparent_in.checked_add(shielded_in) {
        if !money_range(total_in) {
            consensus_valid = false;
            standard_valid = false;
            rejections.push("total input value out of valid money range".to_string());
            (Some(total_in), None, None)
        } else {
            let fee = total_in - total_out_zat;
            let rate = if size_bytes > 0 {
                fee as f64 / size_bytes as f64
            } else {
                0.0
            };
            if fee < 0 {
                consensus_valid = false;
                standard_valid = false;
                rejections.push(format!(
                    "negative fee: total inputs ({total_in} zat) < total outputs ({total_out_zat} zat)"
                ));
            } else if !is_fluxnode {
                let min_relay_fee = policy.min_relay_fee_for_size(size_bytes);
                let tx_min_fee = if size_bytes < FREE_TX_SIZE_LIMIT {
                    0
                } else {
                    min_relay_fee
                };
                if (tx.join_splits.is_empty() || fee < ASYNC_RPC_OPERATION_DEFAULT_MINERS_FEE)
                    && fee < tx_min_fee
                {
                    standard_valid = false;
                    rejections.push(format!(
                        "insufficient fee: {fee} zat < minimum relay fee {tx_min_fee} zat"
                    ));
                } else if min_relay_fee > 0 && fee < min_relay_fee {
                    warnings.push(format!(
                        "fee ({fee} zat) is below min relay fee ({min_relay_fee} zat); subject to free-relay rate limiting"
                    ));
                }

                if rate > HIGH_FEE_RATE_WARN_SAT_PER_BYTE {
                    warnings.push(format!(
                        "excessive fee rate: {rate:.2} sat/B ({fee} zat total; exceeds {HIGH_FEE_RATE_WARN_SAT_PER_BYTE:.0} sat/B)"
                    ));
                } else if fee >= COIN {
                    warnings.push(format!(
                        "high absolute fee: {} FLUX ({fee} zat)",
                        format_flux_amount(fee)
                    ));
                }
            }
            (Some(total_in), Some(fee), Some(rate))
        }
    } else {
        consensus_valid = false;
        standard_valid = false;
        rejections.push("total input value overflow".to_string());
        (None, None, None)
    };

    let accepted = if policy.require_standard {
        consensus_valid && standard_valid && rejections.is_empty()
    } else {
        consensus_valid && rejections.is_empty()
    };
    let verdict = if accepted {
        "WOULD_ACCEPT".to_string()
    } else {
        "REJECTED".to_string()
    };

    Ok(SimulationReport {
        verdict,
        standard_valid,
        consensus_valid,
        network: network_name(chain_params.network).to_string(),
        txid: txid_hex,
        version: tx.version,
        overwintered: tx.f_overwintered,
        version_group_id: tx.version_group_id,
        size_bytes,
        lock_time: tx.lock_time,
        expiry_height: tx.expiry_height,
        locktime_ready,
        tip_height,
        next_height,
        tip_time,
        consensus_branch_id: format!("0x{branch_id:08x}"),
        total_in_zat,
        total_out_zat,
        value_balance_zat: tx.value_balance,
        fee_zat,
        fee_rate_sat_per_byte,
        sigops: total_sigops,
        max_standard_sigops: policy.max_standard_tx_sigops,
        shielded_joinsplits: tx.join_splits.len(),
        shielded_spends: tx.shielded_spends.len(),
        shielded_outputs: tx.shielded_outputs.len(),
        inputs: input_traces,
        outputs: output_traces,
        warnings,
        rejections,
    })
}

fn check_regular_tx_consensus_header(
    tx: &Transaction,
    _next_height: i32,
    sapling_active: bool,
    flux_rebrand_active: bool,
    consensus_valid: &mut bool,
    standard_valid: &mut bool,
    rejections: &mut Vec<String>,
) {
    let has_joinsplit = !tx.join_splits.is_empty();
    let has_spends = !tx.shielded_spends.is_empty();
    let has_outputs = !tx.shielded_outputs.is_empty();

    if !tx.f_overwintered {
        if tx.version < SPROUT_MIN_TX_VERSION {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!("transaction version {} too low", tx.version));
        }
    } else {
        if tx.version < OVERWINTER_MIN_TX_VERSION {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!("overwinter version {} too low", tx.version));
        }
        if tx.version_group_id != OVERWINTER_VERSION_GROUP_ID
            && tx.version_group_id != SAPLING_VERSION_GROUP_ID
        {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!(
                "unknown transaction version_group_id 0x{:08x}",
                tx.version_group_id
            ));
        }
        if tx.expiry_height >= TX_EXPIRY_HEIGHT_THRESHOLD {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!(
                "expiry_height {} exceeds threshold {TX_EXPIRY_HEIGHT_THRESHOLD}",
                tx.expiry_height
            ));
        }
    }

    if tx.vin.is_empty() && !has_joinsplit && !has_spends {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("transaction must have inputs or shielded spends".to_string());
    }
    if tx.vout.is_empty() && !has_joinsplit && !has_outputs {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("transaction must have outputs or shielded outputs".to_string());
    }

    if sapling_active {
        if !tx.f_overwintered {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push("sapling active but transaction is not overwintered".to_string());
        } else {
            if tx.version_group_id != SAPLING_VERSION_GROUP_ID {
                *consensus_valid = false;
                *standard_valid = false;
                rejections.push("invalid sapling version_group_id".to_string());
            }
            if tx.version < SAPLING_MIN_TX_VERSION || tx.version > SAPLING_MAX_TX_VERSION {
                *consensus_valid = false;
                *standard_valid = false;
                rejections.push(format!(
                    "sapling transaction version {} out of range ({SAPLING_MIN_TX_VERSION}..={SAPLING_MAX_TX_VERSION})",
                    tx.version
                ));
            }
        }
    } else if tx.f_overwintered {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("overwinter is not active yet at simulated height".to_string());
    }

    if flux_rebrand_active && !tx.vin.is_empty() && (has_joinsplit || has_outputs) {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("shielded outputs disabled after Flux upgrade".to_string());
    }
}

#[allow(clippy::too_many_arguments)]
fn check_fluxnode_tx_rules<V: ReadOnlyStateView>(
    tx: &Transaction,
    txid: &Hash256,
    next_height: i32,
    chain_params: &ChainParams,
    view: &V,
    is_offline: bool,
    consensus_valid: &mut bool,
    standard_valid: &mut bool,
    warnings: &mut Vec<String>,
    rejections: &mut Vec<String>,
) {
    if !tx.vin.is_empty()
        || !tx.vout.is_empty()
        || !tx.join_splits.is_empty()
        || !tx.shielded_spends.is_empty()
        || !tx.shielded_outputs.is_empty()
    {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push(
            "fluxnode transaction must not contain regular inputs, outputs, or shielded components"
                .to_string(),
        );
    }
    if let Some(fluxnode) = &tx.fluxnode {
        if let Err(err) = fluxnode_validation::validate_fluxnode_tx(fluxnode, tx.version) {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!("fluxnode validation failed: {err}"));
        }
    } else {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("fluxnode transaction missing fluxnode payload".to_string());
    }

    let kamata_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Kamata,
    );
    if !kamata_active {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("fluxnode transaction before Kamata activation".to_string());
    }
    if tx.version == FLUXNODE_TX_UPGRADEABLE_VERSION {
        let p2sh_active = network_upgrade_active(
            next_height,
            &chain_params.consensus.upgrades,
            UpgradeIndex::P2ShNodes,
        );
        if !p2sh_active {
            *consensus_valid = false;
            *standard_valid = false;
            rejections
                .push("fluxnode upgrade transaction before P2SH nodes activation".to_string());
        }
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Start(start))) = tx.fluxnode.as_ref() {
            let pon_active = network_upgrade_active(
                next_height,
                &chain_params.consensus.upgrades,
                UpgradeIndex::Pon,
            );
            if !pon_active {
                if start.flux_tx_version != FLUXNODE_INTERNAL_NORMAL_TX_VERSION
                    && start.flux_tx_version != FLUXNODE_INTERNAL_P2SH_TX_VERSION
                {
                    *consensus_valid = false;
                    *standard_valid = false;
                    rejections.push("fluxnode tx version bits not active yet".to_string());
                }
                if has_flux_tx_delegates_feature(start.flux_tx_version) {
                    *consensus_valid = false;
                    *standard_valid = false;
                    rejections.push("fluxnode delegates feature not active yet".to_string());
                }
            }
        }
    }

    if is_offline {
        warnings.push(
            "offline mode: FluxNode collateral UTXO and deterministic list checks were skipped"
                .to_string(),
        );
    } else if let Err(err) = view.validate_fluxnode_tx(tx, txid, next_height, chain_params) {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push(format!("fluxnode mempool check failed: {err}"));
    }
}

fn compute_shielded_values(
    tx: &Transaction,
    is_fluxnode: bool,
    consensus_valid: &mut bool,
    standard_valid: &mut bool,
    rejections: &mut Vec<String>,
) -> (i64, i64) {
    let mut shielded_in: i64 = 0;
    let mut shielded_out: i64 = 0;

    if tx.shielded_spends.is_empty()
        && tx.shielded_outputs.is_empty()
        && tx.value_balance != 0
        && !is_fluxnode
    {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("non-zero value_balance with no shielded components".to_string());
    }

    if tx.value_balance > MAX_MONEY || tx.value_balance < -MAX_MONEY {
        *consensus_valid = false;
        *standard_valid = false;
        rejections.push("shielded value_balance out of valid money range".to_string());
    } else if tx.value_balance > 0 {
        shielded_in = shielded_in.saturating_add(tx.value_balance);
    } else if tx.value_balance < 0 {
        shielded_out = shielded_out.saturating_add(-tx.value_balance);
    }

    for (idx, js) in tx.join_splits.iter().enumerate() {
        if !money_range(js.vpub_old) || !money_range(js.vpub_new) {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!("joinsplit {idx}: value out of valid money range"));
        }
        if js.vpub_old != 0 && js.vpub_new != 0 {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!(
                "joinsplit {idx}: both vpub_old and vpub_new are non-zero"
            ));
        }
        shielded_out = shielded_out.saturating_add(js.vpub_old);
        shielded_in = shielded_in.saturating_add(js.vpub_new);
    }

    (shielded_in, shielded_out)
}

fn check_shielded_duplicate_nullifiers(
    tx: &Transaction,
    mempool: Option<&SimMempoolSnapshot>,
    consensus_valid: &mut bool,
    standard_valid: &mut bool,
    rejections: &mut Vec<String>,
) {
    let mut sprout_seen = HashSet::new();
    for js in &tx.join_splits {
        for nf in &js.nullifiers {
            if !sprout_seen.insert(*nf) {
                *consensus_valid = false;
                *standard_valid = false;
                rejections.push(format!("duplicate sprout nullifier {}", hash256_to_hex(nf)));
            }
            if let Some(conflict) = mempool.and_then(|mp| mp.sprout_nullifier_conflicts.get(nf)) {
                *standard_valid = false;
                rejections.push(format!(
                    "sprout nullifier {} conflicts with mempool tx {}",
                    hash256_to_hex(nf),
                    hash256_to_hex(conflict)
                ));
            }
        }
    }

    let mut sapling_seen = HashSet::new();
    for spend in &tx.shielded_spends {
        if !sapling_seen.insert(spend.nullifier) {
            *consensus_valid = false;
            *standard_valid = false;
            rejections.push(format!(
                "duplicate sapling nullifier {}",
                hash256_to_hex(&spend.nullifier)
            ));
        }
        if let Some(conflict) =
            mempool.and_then(|mp| mp.sapling_nullifier_conflicts.get(&spend.nullifier))
        {
            *standard_valid = false;
            rejections.push(format!(
                "sapling nullifier {} conflicts with mempool tx {}",
                hash256_to_hex(&spend.nullifier),
                hash256_to_hex(conflict)
            ));
        }
    }
}

fn network_name(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet",
        Network::Regtest => "regtest",
    }
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn format_flux_amount(zat: i64) -> String {
    let sign = if zat < 0 { "-" } else { "" };
    let abs = zat.unsigned_abs();
    let whole = abs / (COIN as u64);
    let frac = abs % (COIN as u64);
    format!("{sign}{whole}.{frac:08}")
}

fn format_u64_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn ansi(use_color: bool, code: &str, text: &str) -> String {
    if use_color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

// ---------------------------------------------------------------------------
// Pretty Terminal Formatter (Sanitized)
// ---------------------------------------------------------------------------

/// Renders a crisp, operator-friendly terminal summary of a `SimulationReport`.
/// All untrusted text fields are passed through `sanitize_terminal_text`.
pub fn format_simulation_report(report: &SimulationReport, use_color: bool) -> String {
    let s = sanitize_terminal_text;
    let mut lines: Vec<String> = Vec::with_capacity(32);

    lines.push(ansi(
        use_color,
        "1;36",
        "Flux Consensus VM Transaction Simulation",
    ));
    lines.push("=".repeat(74));

    let verdict_raw = s(&report.verdict);
    let verdict_badge = if report.verdict == "WOULD_ACCEPT" {
        ansi(use_color, "1;32", &verdict_raw)
    } else {
        ansi(use_color, "1;31", &verdict_raw)
    };
    let cons_label = if report.consensus_valid {
        ansi(use_color, "32", "PASS")
    } else {
        ansi(use_color, "31", "FAIL")
    };
    let std_label = if report.standard_valid {
        ansi(use_color, "32", "PASS")
    } else {
        ansi(use_color, "31", "FAIL")
    };

    lines.push(format!(
        "Verdict:     {verdict_badge}  (consensus: {cons_label} | standard: {std_label})"
    ));
    lines.push(format!("TXID:        {}", s(&report.txid)));
    lines.push(format!(
        "Network:     {}  (tip {} -> next {}, branch {})",
        s(&report.network),
        report.tip_height,
        report.next_height,
        s(&report.consensus_branch_id)
    ));

    let lock_state = if report.locktime_ready {
        ansi(use_color, "32", "ready")
    } else {
        ansi(use_color, "31", "NOT FINAL")
    };
    let ow_tag = if report.overwintered {
        format!("overwintered 0x{:08x}", report.version_group_id)
    } else {
        "sprout".to_string()
    };
    lines.push(format!(
        "Format:      v{} ({ow_tag}) | {} B | locktime {} ({lock_state}) | expiry {}",
        report.version, report.size_bytes, report.lock_time, report.expiry_height
    ));

    let in_str = match report.total_in_zat {
        Some(v) => format!("{} FLUX", format_flux_amount(v)),
        None => "unknown (missing prevout)".to_string(),
    };
    let out_str = format!("{} FLUX", format_flux_amount(report.total_out_zat));
    let fee_str = match (report.fee_zat, report.fee_rate_sat_per_byte) {
        (Some(fee), Some(rate)) => format!(
            "{} zat ({rate:.2} sat/B)",
            if fee >= 0 {
                format_u64_commas(fee as u64)
            } else {
                format!("-{}", format_u64_commas(fee.unsigned_abs()))
            }
        ),
        _ => "unknown".to_string(),
    };
    lines.push(format!(
        "Economics:   in {in_str} | out {out_str} | fee {fee_str}"
    ));
    lines.push(format!(
        "SigOps:      {} / {} standard cap  (shielded: {} JS / {} spends / {} outputs)",
        format_u64_commas(u64::from(report.sigops)),
        format_u64_commas(u64::from(report.max_standard_sigops)),
        report.shielded_joinsplits,
        report.shielded_spends,
        report.shielded_outputs
    ));

    lines.push(String::new());
    lines.push(ansi(
        use_color,
        "1;36",
        &format!("Inputs ({}):", report.inputs.len()),
    ));
    if report.inputs.is_empty() {
        lines.push("  (none)".to_string());
    }
    for inp in &report.inputs {
        let status_badge = match inp.vm_status.as_str() {
            "PASS" => ansi(use_color, "1;32", "PASS"),
            "FAIL" => ansi(use_color, "1;31", "FAIL"),
            other => ansi(use_color, "1;33", &s(other)),
        };
        let src_tag = match (inp.prevout_source, inp.prevout_height) {
            (PrevoutSource::Confirmed, Some(h)) => format!("Confirmed @ {h}"),
            (PrevoutSource::Override, Some(h)) => format!("Override @ {h}"),
            (other, _) => other.to_string(),
        };
        let val_str = match inp.value_zat {
            Some(v) => format!("{} FLUX", format_flux_amount(v)),
            None => "unknown value".to_string(),
        };
        let cb_tag = if inp.is_coinbase {
            match (inp.coinbase_confirmations, inp.coinbase_mature) {
                (Some(c), Some(true)) => format!(" [coinbase mature: {c} conf]"),
                (Some(c), Some(false)) => format!(" [coinbase IMMATURE: {c}/{COINBASE_MATURITY}]"),
                _ => " [coinbase]".to_string(),
            }
        } else {
            String::new()
        };
        lines.push(format!(
            "  #{:<2} {}:{}  [{src_tag}]{cb_tag}  {val_str}  ->  {status_badge}",
            inp.index,
            s(&inp.prevout_txid),
            inp.prevout_vout
        ));

        let type_label = match inp.multisig_policy.as_deref() {
            Some(pol) if inp.script_type == ScriptKind::Multisig => {
                format!("{} ({})", inp.script_type, s(pol))
            }
            _ => inp.script_type.to_string(),
        };
        let sighash_str = if inp.sighash_types.is_empty() {
            "none".to_string()
        } else {
            inp.sighash_types
                .iter()
                .map(|ht| s(ht))
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(format!(
            "      Type:     {type_label} | Sighash: {sighash_str} | SigOps: {} | scriptSig: {} B (push-only: {})",
            inp.sigops, inp.script_sig_bytes, inp.script_sig_push_only
        ));
        if let Some(ref addr) = inp.address {
            lines.push(format!("      Address:  {}", s(addr)));
        }
        if let Some(ref spk_asm) = inp.script_pubkey_asm {
            let display_asm = if spk_asm.is_empty() {
                "(empty)".to_string()
            } else {
                s(spk_asm)
            };
            lines.push(format!("      SPK ASM:  {display_asm}"));
        }
        if let Some(ref redeem_asm) = inp.redeem_script_asm {
            let rlen = inp.redeem_script_bytes.unwrap_or(0);
            lines.push(format!("      Redeem:   {rlen} B | {}", s(redeem_asm)));
        }
        if let Some(ref err) = inp.vm_error {
            lines.push(format!(
                "      VM Error: {}",
                ansi(use_color, "31", &s(err))
            ));
        }
    }

    lines.push(String::new());
    lines.push(ansi(
        use_color,
        "1;36",
        &format!("Outputs ({}):", report.outputs.len()),
    ));
    if report.outputs.is_empty() {
        lines.push("  (none)".to_string());
    }
    for out in &report.outputs {
        let addr_str = out
            .address
            .as_deref()
            .map(s)
            .unwrap_or_else(|| "(no address)".to_string());
        let dust_tag = if out.is_dust {
            format!(" {}", ansi(use_color, "33", "[DUST]"))
        } else {
            String::new()
        };
        let type_label = match out.multisig_policy.as_deref() {
            Some(pol) if out.script_type == ScriptKind::Multisig => {
                format!("{} ({})", out.script_type, s(pol))
            }
            _ => out.script_type.to_string(),
        };
        lines.push(format!(
            "  #{:<2} {} FLUX  {}  {}{dust_tag}",
            out.index,
            format_flux_amount(out.value_zat),
            type_label,
            addr_str
        ));
        let asm = if out.script_pubkey_asm.is_empty() {
            "(empty)".to_string()
        } else {
            s(&out.script_pubkey_asm)
        };
        lines.push(format!("      SPK ASM:  {asm}"));
    }

    if !report.warnings.is_empty() {
        lines.push(String::new());
        lines.push(ansi(
            use_color,
            "1;33",
            &format!("Warnings ({}):", report.warnings.len()),
        ));
        for w in &report.warnings {
            lines.push(format!("  - {}", ansi(use_color, "33", &s(w))));
        }
    }

    if !report.rejections.is_empty() {
        lines.push(String::new());
        lines.push(ansi(
            use_color,
            "1;31",
            &format!("Rejections ({}):", report.rejections.len()),
        ));
        for r in &report.rejections {
            lines.push(format!("  - {}", ansi(use_color, "31", &s(r))));
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use fluxd_chainstate::flatfiles::FlatFileStore;
    use fluxd_chainstate::utxo::{outpoint_key_bytes, UtxoEntry};
    use fluxd_chainstate::validation::ValidationFlags;
    use fluxd_consensus::params::chain_params;
    use fluxd_primitives::hash::hash160;
    use fluxd_primitives::transaction::{TxIn, TxOut};
    use fluxd_script::sighash::{signature_hash, SighashType};
    use fluxd_storage::memory::MemoryStore;
    use fluxd_storage::{Column, WriteBatch};
    use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};

    use crate::mempool::MempoolEntry;
    use crate::pq_vault::{
        assemble_pq_multisig_input, generate_pq_multisig_vault_with_preimages,
        generate_pq_vault_with_preimage, sign_pq_multisig_partial, sign_pq_vault_input,
    };
    use crate::ssp::build_sorted_2of2_script;

    fn test_chainstate(
        tag: &str,
        network: Network,
    ) -> (ChainState<MemoryStore>, ChainParams, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let data_dir = std::env::temp_dir().join(format!(
            "fluxd-txsim-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data_dir).expect("create test dir");
        let blocks_dir = data_dir.join("blocks");
        let blocks = FlatFileStore::new(&blocks_dir, 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(&blocks_dir, "undo", 10_000_000).expect("flatfiles");
        let store = Arc::new(MemoryStore::new());
        let chainstate = ChainState::new(store, blocks, undo);
        let params = chain_params(network);
        let write_lock = Mutex::new(());
        crate::ensure_genesis(
            &chainstate,
            &params,
            &ValidationFlags::default(),
            None,
            &write_lock,
        )
        .expect("ensure genesis");
        (chainstate, params, data_dir)
    }

    fn insert_utxo(
        chainstate: &ChainState<MemoryStore>,
        outpoint: &OutPoint,
        value: i64,
        script_pubkey: Vec<u8>,
        height: u32,
        is_coinbase: bool,
    ) {
        let entry = UtxoEntry {
            value,
            script_pubkey,
            height,
            tx_version: None,
            is_coinbase,
        };
        let key = outpoint_key_bytes(outpoint);
        let mut batch = WriteBatch::new();
        batch.put(Column::Utxo, key.as_bytes(), entry.encode());
        chainstate.commit_batch(batch).expect("commit utxo");
    }

    fn make_keypair(seed_byte: u8) -> (SecretKey, [u8; 33]) {
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[seed_byte; 32]).expect("secret key");
        let pk = PublicKey::from_secret_key(&secp, &sk).serialize();
        (sk, pk)
    }

    fn p2pkh_spk(pubkey: &[u8; 33]) -> Vec<u8> {
        let h = hash160(pubkey);
        let mut spk = Vec::with_capacity(25);
        spk.push(0x76); // OP_DUP
        spk.push(0xa9); // OP_HASH160
        spk.push(0x14);
        spk.extend_from_slice(&h);
        spk.push(0x88); // OP_EQUALVERIFY
        spk.push(0xac); // OP_CHECKSIG
        spk
    }

    fn p2sh_spk(redeem: &[u8]) -> Vec<u8> {
        let h = hash160(redeem);
        let mut spk = Vec::with_capacity(23);
        spk.push(0xa9); // OP_HASH160
        spk.push(0x14);
        spk.extend_from_slice(&h);
        spk.push(0x87); // OP_EQUAL
        spk
    }

    fn push_bytes(out: &mut Vec<u8>, data: &[u8]) {
        if data.len() < 76 {
            out.push(data.len() as u8);
        } else if data.len() <= 255 {
            out.push(OP_PUSHDATA1);
            out.push(data.len() as u8);
        } else {
            out.push(OP_PUSHDATA2);
            out.extend_from_slice(&(data.len() as u16).to_le_bytes());
        }
        out.extend_from_slice(data);
    }

    fn blank_v1_tx(vin: Vec<TxIn>, vout: Vec<TxOut>, lock_time: u32) -> Transaction {
        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin,
            vout,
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

    fn blank_v4_sapling_tx(vin: Vec<TxIn>, vout: Vec<TxOut>, lock_time: u32) -> Transaction {
        Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin,
            vout,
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

    fn sign_p2pkh_input(
        tx: &mut Transaction,
        idx: usize,
        spk: &[u8],
        amount: i64,
        branch_id: u32,
        sk: &SecretKey,
        pk: &[u8; 33],
        sighash_type: u32,
    ) {
        let secp = Secp256k1::new();
        let digest = signature_hash(
            tx,
            Some(idx),
            spk,
            amount,
            SighashType(sighash_type),
            branch_id,
        )
        .expect("sighash");
        let msg = Message::from_digest(digest);
        let mut sig = secp.sign_ecdsa(&msg, sk);
        sig.normalize_s();
        let mut sig_bytes = sig.serialize_der().to_vec();
        sig_bytes.push(sighash_type as u8);
        let mut script_sig = Vec::new();
        push_bytes(&mut script_sig, &sig_bytes);
        push_bytes(&mut script_sig, pk);
        tx.vin[idx].script_sig = script_sig;
    }

    #[test]
    fn vault_display_names_preserve_existing_offline_reports() {
        for (kind, wire, display) in [
            (
                ScriptKind::PqHashVault1of1,
                "PQ Hash Vault (1-of-1)",
                "Hash Vault (1-of-1)",
            ),
            (
                ScriptKind::PqMultisigVault2of2,
                "PQ Multisig Vault (2-of-2)",
                "Hash Vault (2-of-2)",
            ),
            (
                ScriptKind::PqTimelockCltvVault,
                "PQ Timelock / CLTV Vault",
                "Time-Locked Vault (CLTV)",
            ),
        ] {
            assert_eq!(kind.to_string(), display);
            let serialized = serde_json::to_value(kind).unwrap();
            assert_eq!(serialized, wire);
            assert_eq!(
                serde_json::from_value::<ScriptKind>(serialized).unwrap(),
                kind
            );
        }
    }

    #[test]
    fn classify_and_disassemble_all_script_kinds() {
        let (_, pk1) = make_keypair(0x11);
        let (_, pk2) = make_keypair(0x22);
        let (_, pk3) = make_keypair(0x33);

        // P2PKH
        let spk_p2pkh = p2pkh_spk(&pk1);
        assert_eq!(classify_script_type(&spk_p2pkh, None), ScriptKind::P2pkh);
        assert_eq!(
            disassemble_script(&spk_p2pkh),
            "OP_DUP OP_HASH160 <20B> OP_EQUALVERIFY OP_CHECKSIG"
        );

        // P2PK
        let mut spk_p2pk = vec![33u8];
        spk_p2pk.extend_from_slice(&pk1);
        spk_p2pk.push(0xac);
        assert_eq!(classify_script_type(&spk_p2pk, None), ScriptKind::P2pk);

        // OP_RETURN
        let spk_opret = vec![OP_RETURN, 0x04, b'f', b'l', b'u', b'x'];
        assert_eq!(classify_script_type(&spk_opret, None), ScriptKind::OpReturn);
        assert_eq!(disassemble_script(&spk_opret), "OP_RETURN <4B>");

        // PQ Hash Vault (1-of-1)
        let pq1 = generate_pq_vault_with_preimage(&pk1, [0x42; 32], Network::Mainnet).unwrap();
        assert_eq!(
            classify_script_type(&pq1.script_pubkey, None),
            ScriptKind::P2sh
        );
        assert_eq!(
            classify_script_type(&pq1.script_pubkey, Some(&pq1.redeem_script)),
            ScriptKind::PqHashVault1of1
        );
        assert_eq!(
            disassemble_script(&pq1.redeem_script),
            "OP_SHA256 <32B> OP_EQUALVERIFY <33B> OP_CHECKSIG"
        );

        // PQ Multisig Vault (2-of-2)
        let pq2 = generate_pq_multisig_vault_with_preimages(
            &pk1,
            [0xaa; 32],
            &pk2,
            [0xbb; 32],
            Network::Mainnet,
        )
        .unwrap();
        assert_eq!(
            classify_script_type(&pq2.script_pubkey, Some(&pq2.redeem_script)),
            ScriptKind::PqMultisigVault2of2
        );
        assert!(disassemble_script(&pq2.redeem_script).contains("OP_CHECKMULTISIG"));

        // SSP 2-of-2 Multisig
        let ssp_redeem = build_sorted_2of2_script(&pk1, &pk2).unwrap();
        let ssp_spk = p2sh_spk(&ssp_redeem);
        assert_eq!(
            classify_script_type(&ssp_spk, Some(&ssp_redeem)),
            ScriptKind::Ssp2of2Multisig
        );

        // 2-of-3 M-of-N Multisig
        let mut ms23 = vec![0x52]; // OP_2
        push_bytes(&mut ms23, &pk1);
        push_bytes(&mut ms23, &pk2);
        push_bytes(&mut ms23, &pk3);
        ms23.push(0x53); // OP_3
        ms23.push(OP_CHECKMULTISIG);
        assert_eq!(
            classify_script_type(&p2sh_spk(&ms23), Some(&ms23)),
            ScriptKind::Multisig
        );
        assert_eq!(parse_multisig_script(&ms23), Some((2, 3)));

        // PQ Timelock / CLTV Vault
        let mut cltv_redeem = vec![0x03, 0x10, 0x27, 0x00, OP_CHECKLOCKTIMEVERIFY, 0x75]; // <10000> CLTV DROP
        cltv_redeem.extend_from_slice(&pq1.redeem_script);
        assert_eq!(
            classify_script_type(&p2sh_spk(&cltv_redeem), Some(&cltv_redeem)),
            ScriptKind::PqTimelockCltvVault
        );
        assert!(disassemble_script(&cltv_redeem).contains("OP_CHECKLOCKTIMEVERIFY"));

        // Data byte 0xb1 inside a push must NOT falsely classify as CLTV!
        let mut fake_cltv_push = vec![0x20];
        fake_cltv_push.extend_from_slice(&[OP_CHECKLOCKTIMEVERIFY; 32]);
        fake_cltv_push.push(0x75); // OP_DROP
        fake_cltv_push.push(0x51); // OP_1
        assert_eq!(
            classify_script_type(&p2sh_spk(&fake_cltv_push), Some(&fake_cltv_push)),
            ScriptKind::P2sh
        );

        // Custom script
        assert_eq!(
            classify_script_type(&[0x51, 0x52, 0x93], None),
            ScriptKind::Custom
        );

        // Bounded disassembly on oversized script
        let huge = vec![0x61u8; 500];
        let disasm = disassemble_script(&huge);
        assert!(disasm.contains("truncated"), "expected bounded truncation");
        assert!(disasm.len() < MAX_DISASM_BYTES + 64);

        // extract_p2sh_redeem_script rejects non-push-only & empty
        assert_eq!(extract_p2sh_redeem_script(&[]), None);
        assert_eq!(extract_p2sh_redeem_script(&[0x61]), None);
        let mut valid_sig = Vec::new();
        push_bytes(&mut valid_sig, &[1, 2, 3]);
        push_bytes(&mut valid_sig, &pq1.redeem_script);
        assert_eq!(
            extract_p2sh_redeem_script(&valid_sig),
            Some(pq1.redeem_script.clone())
        );
    }

    #[test]
    fn valid_p2pkh_spend_passes_with_exact_economics_and_zero_mutation() {
        let (chainstate, params, data_dir) = test_chainstate("p2pkh-ok", Network::Regtest);
        let (sk, pk) = make_keypair(0x21);
        let spk = p2pkh_spk(&pk);
        let prevout = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        insert_utxo(&chainstate, &prevout, 100_000_000, spk.clone(), 0, false);

        let (_, dest_pk) = make_keypair(0x22);
        let mut tx = blank_v1_tx(
            vec![TxIn {
                prevout: prevout.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 99_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        sign_p2pkh_input(&mut tx, 0, &spk, 100_000_000, 0, &sk, &pk, SIGHASH_ALL);

        let raw = tx.consensus_encode().expect("encode tx");
        let raw_hex = hex_encode(&raw);
        let mempool = Mempool::new(1024 * 1024);
        let rev_before = mempool.revision();
        let policy = MempoolPolicy::standard(100, true);

        let report =
            simulate_transaction(&raw_hex, &chainstate, Some(&mempool), &params, &policy, &[])
                .expect("simulate");

        assert_eq!(report.verdict, "WOULD_ACCEPT");
        assert!(report.consensus_valid);
        assert!(report.standard_valid);
        assert!(report.rejections.is_empty());
        assert!(report.warnings.is_empty());
        assert_eq!(report.size_bytes, raw.len());
        assert_eq!(report.total_in_zat, Some(100_000_000));
        assert_eq!(report.total_out_zat, 99_990_000);
        assert_eq!(report.fee_zat, Some(10_000));
        let expected_rate = 10_000.0 / (raw.len() as f64);
        assert!((report.fee_rate_sat_per_byte.unwrap() - expected_rate).abs() < 1e-6);
        assert_eq!(report.sigops, 1);
        assert!(report.locktime_ready);

        assert_eq!(report.inputs.len(), 1);
        assert_eq!(report.inputs[0].prevout_source, PrevoutSource::Confirmed);
        assert_eq!(report.inputs[0].script_type, ScriptKind::P2pkh);
        assert_eq!(report.inputs[0].vm_status, "PASS");
        assert_eq!(
            report.inputs[0].sighash_type.as_deref(),
            Some("SIGHASH_ALL")
        );
        assert!(report.inputs[0].vm_error.is_none());

        assert_eq!(report.outputs.len(), 1);
        assert_eq!(report.outputs[0].script_type, ScriptKind::P2pkh);
        assert!(!report.outputs[0].is_dust);
        assert!(report.outputs[0].address.is_some());

        // Strict read-only invariant check
        assert_eq!(mempool.size(), 0);
        assert_eq!(mempool.revision(), rev_before);
        assert!(chainstate.utxo_entry(&prevout).unwrap().is_some());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn valid_pq_hash_vault_and_2of2_multisig_spend_pass_and_format_cleanly() {
        let (chainstate, params, data_dir) = test_chainstate("pq-vault", Network::Regtest);
        let (sk, pk) = make_keypair(0x31);
        let preimage = [0x5au8; 32];
        let vault = generate_pq_vault_with_preimage(&pk, preimage, Network::Regtest).unwrap();

        let prevout = OutPoint {
            hash: [0x22; 32],
            index: 1,
        };
        insert_utxo(
            &chainstate,
            &prevout,
            50_000_000,
            vault.script_pubkey.clone(),
            0,
            false,
        );

        let (_, dest_pk) = make_keypair(0x32);
        let mut tx = blank_v1_tx(
            vec![TxIn {
                prevout,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 49_995_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        sign_pq_vault_input(
            &mut tx,
            0,
            50_000_000,
            0,
            &sk,
            &preimage,
            &vault.redeem_script,
        )
        .expect("sign pq vault");

        let raw_hex = hex_encode(&tx.consensus_encode().unwrap());
        let policy = MempoolPolicy::standard(100, true);
        let report =
            simulate_transaction(&raw_hex, &chainstate, None, &params, &policy, &[]).unwrap();

        assert_eq!(report.verdict, "WOULD_ACCEPT");
        assert!(report.consensus_valid);
        assert!(report.standard_valid);
        assert_eq!(report.inputs[0].script_type, ScriptKind::PqHashVault1of1);
        assert_eq!(report.inputs[0].vm_status, "PASS");
        assert_eq!(report.inputs[0].redeem_script_bytes, Some(70));
        assert_eq!(
            report.inputs[0].redeem_script_asm.as_deref(),
            Some("OP_SHA256 <32B> OP_EQUALVERIFY <33B> OP_CHECKSIG")
        );
        assert_eq!(
            report.inputs[0].sighash_type.as_deref(),
            Some("SIGHASH_ALL")
        );

        let rendered = format_simulation_report(&report, false);
        assert!(rendered.contains("WOULD_ACCEPT"));
        assert!(rendered.contains("Hash Vault (1-of-1)"));
        assert!(rendered.contains("OP_SHA256 <32B> OP_EQUALVERIFY <33B> OP_CHECKSIG"));
        assert!(rendered.contains("PASS"));

        // Also test 2-of-2 PQ Multisig Vault on Mainnet offline (Sapling v4)
        let (sk_a, pk_a) = make_keypair(0x41);
        let (sk_b, pk_b) = make_keypair(0x42);
        let pre_a = [0x11; 32];
        let pre_b = [0x22; 32];
        let ms_vault =
            generate_pq_multisig_vault_with_preimages(&pk_a, pre_a, &pk_b, pre_b, Network::Mainnet)
                .unwrap();
        let ms_prev = OutPoint {
            hash: [0x99; 32],
            index: 0,
        };
        let mainnet_params = chain_params(Network::Mainnet);
        let branch_id = current_epoch_branch_id(2_020_001, &mainnet_params.consensus.upgrades);
        let mut ms_tx = blank_v4_sapling_tx(
            vec![TxIn {
                prevout: ms_prev.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 29_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        let (pka_ret, sig_a) = sign_pq_multisig_partial(
            &ms_tx,
            0,
            30_000_000,
            branch_id,
            &sk_a,
            &ms_vault.redeem_script,
        )
        .unwrap();
        let (pkb_ret, sig_b) = sign_pq_multisig_partial(
            &ms_tx,
            0,
            30_000_000,
            branch_id,
            &sk_b,
            &ms_vault.redeem_script,
        )
        .unwrap();
        assemble_pq_multisig_input(
            &mut ms_tx,
            0,
            30_000_000,
            branch_id,
            (&pka_ret, &sig_a),
            (&pkb_ret, &sig_b),
            &pre_a,
            &pre_b,
            &ms_vault.redeem_script,
        )
        .unwrap();

        let ms_hex = hex_encode(&ms_tx.consensus_encode().unwrap());
        let ms_report = simulate_transaction_offline(
            &ms_hex,
            &mainnet_params,
            &policy,
            &[SimPrevoutOverride {
                txid: ms_prev.hash,
                vout: ms_prev.index,
                value: 30_000_000,
                script_pubkey: ms_vault.script_pubkey.clone(),
                height: Some(2_020_000),
                is_coinbase: false,
            }],
            None,
            None,
        )
        .unwrap();
        assert_eq!(ms_report.verdict, "WOULD_ACCEPT");
        assert_eq!(
            ms_report.inputs[0].script_type,
            ScriptKind::PqMultisigVault2of2
        );
        assert_eq!(ms_report.inputs[0].sighash_types.len(), 2);
        assert_eq!(ms_report.inputs[0].vm_status, "PASS");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn tampered_pq_preimage_and_invalid_sig_report_exact_script_errors() {
        let (chainstate, params, data_dir) = test_chainstate("bad-script", Network::Regtest);
        let (sk, pk) = make_keypair(0x51);
        let preimage = [0x77; 32];
        let vault = generate_pq_vault_with_preimage(&pk, preimage, Network::Regtest).unwrap();

        let prevout = OutPoint {
            hash: [0x33; 32],
            index: 0,
        };
        insert_utxo(
            &chainstate,
            &prevout,
            10_000_000,
            vault.script_pubkey.clone(),
            0,
            false,
        );

        let (_, dest_pk) = make_keypair(0x52);
        let mut tx = blank_v1_tx(
            vec![TxIn {
                prevout,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 9_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        sign_pq_vault_input(
            &mut tx,
            0,
            10_000_000,
            0,
            &sk,
            &preimage,
            &vault.redeem_script,
        )
        .expect("sign pq");

        // Tamper 1 bit of the 32-byte preimage pushed right before the 70-byte redeemScript.
        let mut tampered_tx = tx.clone();
        let sig_len = tampered_tx.vin[0].script_sig[0] as usize;
        let preimage_offset = 1 + sig_len + 1;
        tampered_tx.vin[0].script_sig[preimage_offset] ^= 0x01;

        let policy = MempoolPolicy::standard(100, true);
        let raw_tampered = hex_encode(&tampered_tx.consensus_encode().unwrap());
        let report =
            simulate_transaction(&raw_tampered, &chainstate, None, &params, &policy, &[]).unwrap();
        assert_eq!(report.verdict, "REJECTED");
        assert!(!report.consensus_valid);
        assert!(!report.standard_valid);
        assert_eq!(report.inputs[0].vm_status, "FAIL");
        assert!(report.inputs[0]
            .vm_error
            .as_deref()
            .unwrap_or("")
            .contains("EvalFalse"));

        // Now test a valid-consensus but non-standard script (non-minimal pushdata OP_PUSHDATA1 <33>)
        let (sk2, pk2) = make_keypair(0x53);
        let spk2 = p2pkh_spk(&pk2);
        let prev2 = OutPoint {
            hash: [0x34; 32],
            index: 0,
        };
        insert_utxo(&chainstate, &prev2, 10_000_000, spk2.clone(), 0, false);
        let mut nonmin_tx = blank_v1_tx(
            vec![TxIn {
                prevout: prev2,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 9_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        let digest = signature_hash(
            &nonmin_tx,
            Some(0),
            &spk2,
            10_000_000,
            SighashType(SIGHASH_ALL),
            0,
        )
        .unwrap();
        let secp = Secp256k1::new();
        let mut sig = secp.sign_ecdsa(&Message::from_digest(digest), &sk2);
        sig.normalize_s();
        let mut sig_bytes = sig.serialize_der().to_vec();
        sig_bytes.push(SIGHASH_ALL as u8);
        let mut nonmin_scriptsig = Vec::new();
        push_bytes(&mut nonmin_scriptsig, &sig_bytes);
        nonmin_scriptsig.push(OP_PUSHDATA1); // non-minimal encoding for 33-byte pubkey
        nonmin_scriptsig.push(33);
        nonmin_scriptsig.extend_from_slice(&pk2);
        nonmin_tx.vin[0].script_sig = nonmin_scriptsig;

        let raw_nonmin = hex_encode(&nonmin_tx.consensus_encode().unwrap());
        let nonmin_report =
            simulate_transaction(&raw_nonmin, &chainstate, None, &params, &policy, &[]).unwrap();
        assert_eq!(nonmin_report.verdict, "REJECTED");
        assert!(nonmin_report.consensus_valid);
        assert!(!nonmin_report.standard_valid);
        assert_eq!(nonmin_report.inputs[0].standard_script_valid, Some(false));
        assert_eq!(nonmin_report.inputs[0].consensus_script_valid, Some(true));
        assert!(nonmin_report.inputs[0]
            .vm_error
            .as_deref()
            .unwrap_or("")
            .contains("MinimalData"));

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn missing_utxo_is_rejected_cleanly() {
        let (chainstate, params, data_dir) = test_chainstate("missing-utxo", Network::Regtest);
        let (_, dest_pk) = make_keypair(0x61);
        let tx = blank_v1_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: [0xde; 32],
                    index: 7,
                },
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 100_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        let raw_hex = hex_encode(&tx.consensus_encode().unwrap());
        let policy = MempoolPolicy::standard(100, true);
        let report =
            simulate_transaction(&raw_hex, &chainstate, None, &params, &policy, &[]).unwrap();

        assert_eq!(report.verdict, "REJECTED");
        assert!(!report.consensus_valid);
        assert_eq!(report.inputs[0].prevout_source, PrevoutSource::Missing);
        assert_eq!(report.inputs[0].vm_status, "SKIPPED");
        assert_eq!(report.total_in_zat, None);
        assert_eq!(report.fee_zat, None);
        assert!(report
            .rejections
            .iter()
            .any(|r| r.contains("missing prevout")));

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn coinbase_maturity_rejects_immature_and_accepts_mature() {
        let (chainstate, params, data_dir) = test_chainstate("coinbase-mat", Network::Regtest);
        let (sk, pk) = make_keypair(0x71);
        let spk = p2pkh_spk(&pk);
        let prevout = OutPoint {
            hash: [0x44; 32],
            index: 0,
        };
        insert_utxo(&chainstate, &prevout, 100_000_000, spk.clone(), 10, true);

        let (_, dest_pk) = make_keypair(0x72);
        let mut tx = blank_v1_tx(
            vec![TxIn {
                prevout,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 99_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        sign_p2pkh_input(&mut tx, 0, &spk, 100_000_000, 0, &sk, &pk, SIGHASH_ALL);
        let raw_hex = hex_encode(&tx.consensus_encode().unwrap());
        let policy = MempoolPolicy::standard(100, true);

        // Tip 50 -> next height 51 -> 41 confirmations < 100
        let immature = simulate_transaction_with_options(
            &raw_hex,
            &chainstate,
            None,
            &params,
            &policy,
            &[],
            &SimOptions {
                tip_height_override: Some(50),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(immature.verdict, "REJECTED");
        assert!(!immature.consensus_valid);
        assert_eq!(immature.inputs[0].coinbase_mature, Some(false));
        assert_eq!(immature.inputs[0].coinbase_confirmations, Some(41));
        assert!(immature
            .rejections
            .iter()
            .any(|r| r.contains("premature spend of coinbase")));

        // Tip 110 -> next height 111 -> 101 confirmations >= 100
        let mature = simulate_transaction_with_options(
            &raw_hex,
            &chainstate,
            None,
            &params,
            &policy,
            &[],
            &SimOptions {
                tip_height_override: Some(110),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(mature.verdict, "WOULD_ACCEPT");
        assert_eq!(mature.inputs[0].coinbase_mature, Some(true));
        assert_eq!(mature.inputs[0].coinbase_confirmations, Some(101));

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn dust_output_and_excessive_fee_surface_warnings() {
        let (chainstate, params, data_dir) = test_chainstate("dust-fee", Network::Regtest);
        let (sk, pk) = make_keypair(0x81);
        let spk = p2pkh_spk(&pk);
        let prevout = OutPoint {
            hash: [0x55; 32],
            index: 0,
        };
        insert_utxo(&chainstate, &prevout, 100_000_000, spk.clone(), 0, false);

        let (_, dest_pk) = make_keypair(0x82);
        // Output 10 zat (dust!) and fee 99,999,990 zat (> 400,000 sat/B!)
        let mut tx = blank_v1_tx(
            vec![TxIn {
                prevout,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 10,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        sign_p2pkh_input(&mut tx, 0, &spk, 100_000_000, 0, &sk, &pk, SIGHASH_ALL);
        let raw_hex = hex_encode(&tx.consensus_encode().unwrap());

        // Non-strict regtest policy: consensus valid, warnings surface dust + excessive fee
        let permissive_policy = MempoolPolicy::standard(100, false);
        let report = simulate_transaction(
            &raw_hex,
            &chainstate,
            None,
            &params,
            &permissive_policy,
            &[],
        )
        .unwrap();
        assert!(report.outputs[0].is_dust);
        assert!(report.warnings.iter().any(|w| w.contains("dust")));
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("excessive fee rate")));
        assert_eq!(report.verdict, "WOULD_ACCEPT");

        // Strict mainnet policy: dust also rejected as non-standard (consensus still valid)
        let strict_policy = MempoolPolicy::standard(100, true);
        let strict_report =
            simulate_transaction(&raw_hex, &chainstate, None, &params, &strict_policy, &[])
                .unwrap();
        assert!(strict_report.consensus_valid);
        assert!(!strict_report.standard_valid);
        assert_eq!(strict_report.verdict, "REJECTED");
        assert!(strict_report.warnings.iter().any(|w| w.contains("dust")));
        assert!(strict_report
            .warnings
            .iter()
            .any(|w| w.contains("excessive fee rate")));

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn non_final_locktime_and_cltv_vault_behave_accurately() {
        let (chainstate, params, data_dir) = test_chainstate("locktime", Network::Regtest);
        let (sk, pk) = make_keypair(0x91);
        let spk = p2pkh_spk(&pk);
        let prevout = OutPoint {
            hash: [0x66; 32],
            index: 0,
        };
        insert_utxo(&chainstate, &prevout, 10_000_000, spk.clone(), 0, false);

        let (_, dest_pk) = make_keypair(0x92);
        let mut tx = blank_v1_tx(
            vec![TxIn {
                prevout,
                script_sig: Vec::new(),
                sequence: 0xffff_fffe,
            }],
            vec![TxOut {
                value: 9_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            500_000,
        );
        sign_p2pkh_input(&mut tx, 0, &spk, 10_000_000, 0, &sk, &pk, SIGHASH_ALL);
        let raw_hex = hex_encode(&tx.consensus_encode().unwrap());
        let policy = MempoolPolicy::standard(100, true);

        // At tip height 10 (next height 11 < 500_000) -> NOT FINAL
        let early = simulate_transaction_with_options(
            &raw_hex,
            &chainstate,
            None,
            &params,
            &policy,
            &[],
            &SimOptions {
                tip_height_override: Some(10),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!early.locktime_ready);
        assert!(!early.consensus_valid);
        assert_eq!(early.verdict, "REJECTED");
        assert!(early.warnings.iter().any(|w| w.contains("non-final")));
        assert!(early.rejections.iter().any(|r| r.contains("not final")));

        // At tip height 500_000 (next height 500_001 > 500_000) -> FINAL
        let ready = simulate_transaction_with_options(
            &raw_hex,
            &chainstate,
            None,
            &params,
            &policy,
            &[],
            &SimOptions {
                tip_height_override: Some(500_000),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ready.locktime_ready);
        assert_eq!(ready.verdict, "WOULD_ACCEPT");

        // CLTV P2SH Vault check: <100> OP_CHECKLOCKTIMEVERIFY OP_DROP <pk> OP_CHECKSIG
        let mut cltv_redeem = vec![0x01, 100, OP_CHECKLOCKTIMEVERIFY, 0x75];
        push_bytes(&mut cltv_redeem, &pk);
        cltv_redeem.push(0xac); // OP_CHECKSIG
        let cltv_spk = p2sh_spk(&cltv_redeem);
        let cltv_prev = OutPoint {
            hash: [0x67; 32],
            index: 0,
        };
        insert_utxo(&chainstate, &cltv_prev, 10_000_000, cltv_spk, 0, false);

        let mut cltv_tx = blank_v1_tx(
            vec![TxIn {
                prevout: cltv_prev,
                script_sig: Vec::new(),
                sequence: 0xffff_fffe,
            }],
            vec![TxOut {
                value: 9_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            50, // < 100 -> fails OP_CHECKLOCKTIMEVERIFY in VM!
        );
        let digest = signature_hash(
            &cltv_tx,
            Some(0),
            &cltv_redeem,
            10_000_000,
            SighashType(SIGHASH_ALL),
            0,
        )
        .unwrap();
        let secp = Secp256k1::new();
        let mut sig = secp.sign_ecdsa(&Message::from_digest(digest), &sk);
        sig.normalize_s();
        let mut sig_bytes = sig.serialize_der().to_vec();
        sig_bytes.push(SIGHASH_ALL as u8);
        let mut ss = Vec::new();
        push_bytes(&mut ss, &sig_bytes);
        push_bytes(&mut ss, &cltv_redeem);
        cltv_tx.vin[0].script_sig = ss;

        let cltv_fail = simulate_transaction_with_options(
            &hex_encode(&cltv_tx.consensus_encode().unwrap()),
            &chainstate,
            None,
            &params,
            &policy,
            &[],
            &SimOptions {
                tip_height_override: Some(200),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cltv_fail.verdict, "REJECTED");
        assert_eq!(
            cltv_fail.inputs[0].script_type,
            ScriptKind::PqTimelockCltvVault
        );
        assert!(cltv_fail.inputs[0]
            .vm_error
            .as_deref()
            .unwrap_or("")
            .contains("LockTime"));

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn mempool_parent_resolution_and_policy_caps_work() {
        let (chainstate, params, data_dir) = test_chainstate("mempool-parent", Network::Regtest);
        let (sk, pk) = make_keypair(0xa1);
        let spk = p2pkh_spk(&pk);

        // Put an unconfirmed parent tx in mempool
        let parent_tx = blank_v1_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: [0x01; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 20_000_000,
                script_pubkey: spk.clone(),
            }],
            0,
        );
        let parent_txid = parent_tx.txid().unwrap();
        let parent_raw = parent_tx.consensus_encode().unwrap();

        let mut mempool = Mempool::new(1024 * 1024);
        mempool
            .insert(MempoolEntry {
                txid: parent_txid,
                tx: parent_tx,
                raw: parent_raw,
                time: 1_700_000_000,
                height: 0,
                fee: 10_000,
                value_in: 20_010_000,
                modified_size: 100,
                priority: 0.0,
                was_clear_at_entry: true,
                fee_delta: 0,
                priority_delta: 0.0,
                spent_outpoints: vec![OutPoint {
                    hash: [0x01; 32],
                    index: 0,
                }],
                parents: Vec::new(),
                sigops: 1,
            })
            .expect("insert parent");

        let rev_before = mempool.revision();
        let (_, dest_pk) = make_keypair(0xa2);
        let mut child_tx = blank_v1_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: parent_txid,
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 19_990_000,
                script_pubkey: p2pkh_spk(&dest_pk),
            }],
            0,
        );
        sign_p2pkh_input(
            &mut child_tx,
            0,
            &spk,
            20_000_000,
            0,
            &sk,
            &pk,
            SIGHASH_ALL | SIGHASH_ANYONECANPAY,
        );

        let policy = MempoolPolicy::standard(100, true);
        let report = simulate_transaction(
            &hex_encode(&child_tx.consensus_encode().unwrap()),
            &chainstate,
            Some(&mempool),
            &params,
            &policy,
            &[],
        )
        .unwrap();

        assert_eq!(report.verdict, "WOULD_ACCEPT");
        assert_eq!(report.inputs[0].prevout_source, PrevoutSource::Mempool);
        assert_eq!(report.inputs[0].vm_status, "PASS");
        assert_eq!(
            report.inputs[0].sighash_type.as_deref(),
            Some("SIGHASH_ALL|ANYONECANPAY")
        );
        assert!(report
            .warnings
            .iter()
            .any(|w| w.contains("unconfirmed mempool output")));
        assert_eq!(mempool.size(), 1);
        assert_eq!(mempool.revision(), rev_before);

        // Duplicate input + negative fee + over 4,000 sigops
        let dup_tx = blank_v1_tx(
            vec![
                TxIn {
                    prevout: OutPoint {
                        hash: parent_txid,
                        index: 0,
                    },
                    script_sig: Vec::new(),
                    sequence: u32::MAX,
                },
                TxIn {
                    prevout: OutPoint {
                        hash: parent_txid,
                        index: 0,
                    },
                    script_sig: Vec::new(),
                    sequence: u32::MAX,
                },
            ],
            vec![TxOut {
                value: 50_000_000,                // exceeds 2 * 20M -> negative fee
                script_pubkey: vec![0xac; 4_001], // 4,001 OP_CHECKSIG -> over 4,000 cap
            }],
            0,
        );
        let bad_report = simulate_transaction(
            &hex_encode(&dup_tx.consensus_encode().unwrap()),
            &chainstate,
            Some(&mempool),
            &params,
            &policy,
            &[],
        )
        .unwrap();
        assert_eq!(bad_report.verdict, "REJECTED");
        assert!(bad_report.inputs[1].duplicate_input);
        assert!(bad_report.sigops > 4_000);
        assert!(bad_report.fee_zat.unwrap() < 0);
        assert!(bad_report
            .rejections
            .iter()
            .any(|r| r.contains("duplicate input")));
        assert!(bad_report
            .rejections
            .iter()
            .any(|r| r.contains("negative fee")));
        assert!(bad_report
            .rejections
            .iter()
            .any(|r| r.contains("too-many-sigops")));

        // Bad hex / bad consensus bytes
        assert!(matches!(
            simulate_transaction("not-hex!", &chainstate, None, &params, &policy, &[]),
            Err(TxSimError::InvalidHex(_))
        ));
        assert!(matches!(
            simulate_transaction("01000000", &chainstate, None, &params, &policy, &[]),
            Err(TxSimError::DecodeFailed(_))
        ));

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn formatter_sanitizes_control_and_bidi_characters() {
        let report = SimulationReport {
            verdict: "REJECTED\x1b[31m".to_string(),
            standard_valid: false,
            consensus_valid: false,
            network: "mainnet\u{202E}".to_string(),
            txid: "aa".repeat(32),
            version: 4,
            overwintered: true,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            size_bytes: 200,
            lock_time: 0,
            expiry_height: 0,
            locktime_ready: true,
            tip_height: 100,
            next_height: 101,
            tip_time: 1_700_000_000,
            consensus_branch_id: "0x76b809bb".to_string(),
            total_in_zat: None,
            total_out_zat: 1000,
            value_balance_zat: 0,
            fee_zat: None,
            fee_rate_sat_per_byte: None,
            sigops: 1,
            max_standard_sigops: 4_000,
            shielded_joinsplits: 0,
            shielded_spends: 0,
            shielded_outputs: 0,
            inputs: Vec::new(),
            outputs: Vec::new(),
            warnings: vec!["warn\x1b]52;c;evil\x07".to_string()],
            rejections: vec!["reject\u{202E}spoof".to_string()],
        };
        let rendered = format_simulation_report(&report, false);
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(!rendered.contains('\u{202E}'));
    }
}
