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
use fluxd_primitives::outpoint::OutPoint;
#[cfg(test)]
use secp256k1::Secp256k1;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::mempool::Mempool;
use crate::pq_vault::pq_vault_script_pubkey;
use crate::ssp::hex_decode;
use crate::wallet::{StagedPrivateFile, Wallet};

pub const PQ_TIMELOCK_VAULTS_FILE_NAME: &str = "pq_timelock_vaults.json";
pub const PQ_TIMELOCK_SEAL_AAD: &[u8] = b"fluxd-pq-timelock-v1";

pub use fluxd_vaults::pq_timelock::*;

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
    /// A hot wallet stores only the public half of the emergency branch,
    /// even when the separate recovery kit was generated on this machine.
    pub(crate) fn hot_clawback(
        spec: &PqClawbackVaultSpec,
        hot_wif: String,
        label: Option<String>,
        created_at: u64,
    ) -> Self {
        Self {
            kind: PqTimelockVaultKind::Clawback,
            address: spec.address.clone(),
            label,
            redeem_script_hex: crate::ssp::hex_encode(&spec.redeem_script),
            locktime: spec.unlock_locktime,
            locktime_kind: LocktimeKind::BlockHeight,
            creation_height: Some(spec.creation_height),
            delay_blocks: Some(spec.delay_blocks),
            immediate_pubkey_hex: crate::ssp::hex_encode(&spec.emergency_pubkey),
            immediate_commit_hex: crate::ssp::hex_encode(&spec.emergency_commit),
            immediate_privkey_wif: None,
            immediate_preimage_hex: None,
            delayed_pubkey_hex: crate::ssp::hex_encode(&spec.hot_pubkey),
            delayed_commit_hex: crate::ssp::hex_encode(&spec.hot_commit),
            delayed_privkey_wif: Some(hot_wif),
            delayed_preimage_hex: Some(crate::ssp::hex_encode(&spec.hot_preimage)),
            created_at,
            archived: false,
            spent_txid: None,
            spent_branch: None,
            pending_spend_txid: None,
            pending_spend_branch: None,
        }
    }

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
    use fluxd_primitives::hash::{hex_encode, sha256};
    use fluxd_primitives::transaction::Transaction;
    use fluxd_primitives::transaction::{TxIn, TxOut, SAPLING_VERSION_GROUP_ID};
    use fluxd_script::interpreter::{
        is_push_only, script_sigop_count, verify_script, MAX_SCRIPT_ELEMENT_SIZE,
        STANDARD_SCRIPT_VERIFY_FLAGS,
    };
    use fluxd_script::interpreter::{p2sh_sigop_count, ScriptError};
    use secp256k1::{PublicKey, SecretKey};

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

        let kit = build_heir_recovery_kit(&vault, None, Network::Mainnet);
        assert!(kit
            .spend_instructions
            .contains("Never put the WIF or preimage on the command line"));
        assert!(kit.spend_instructions.contains("--preimage-file"));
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

        let kit = build_emergency_recovery_kit(&vault, None, Network::Mainnet);
        assert!(kit
            .clawback_instructions
            .contains("Never put the WIF or preimage on the command line"));
        assert!(kit.clawback_instructions.contains("--preimage-file"));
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
            let mut unclean = vec![0];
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
