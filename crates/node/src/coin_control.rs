//! FluxNode collateral lock guard and coin control persistence.
//!
//! Protects FluxNode collateral UTXOs (both actively registered deterministic FluxNode
//! outpoints and exact tier collateral amounts of 1,000 / 12,500 / 40,000 FLUX) from
//! accidental spending, while supporting persistent manual locks, explicit collateral
//! unlock overrides, manual input selection, and UTXO fragmentation analysis.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::{ChainState, ChainStateError};
use fluxd_consensus::constants::COINBASE_MATURITY;
use fluxd_consensus::money::COIN;
use fluxd_consensus::params::hash256_from_hex;
use fluxd_fluxnode::storage::FluxnodeStatus;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_storage::KeyValueStore;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::stats::hash256_to_hex;
use crate::wallet::write_private_file_atomic;

pub const COIN_CONTROL_FILE_NAME: &str = "coin_control.json";
pub const COIN_CONTROL_STORE_VERSION: u32 = 1;

/// Exact FluxNode v2 collateral amounts in zatoshis.
pub const CUMULUS_COLLATERAL_ZAT: i64 = 1_000 * COIN;
pub const NIMBUS_COLLATERAL_ZAT: i64 = 12_500 * COIN;
pub const STRATUS_COLLATERAL_ZAT: i64 = 40_000 * COIN;

/// Standard P2PKH dust threshold in zatoshis at the default 1,000 zat/kB relay fee.
pub const DEFAULT_DUST_THRESHOLD_ZAT: i64 = 546;
/// Threshold below which a non-dust UTXO is counted as a small/fragmented UTXO (< 1 FLUX).
pub const SMALL_UTXO_THRESHOLD_ZAT: i64 = COIN;
/// Default relay fee rate (zatoshis per kB) used when estimating consolidation fees.
pub const DEFAULT_CONSOLIDATION_FEE_PER_KB: i64 = 1_000;
/// Typical signed P2PKH input size in bytes.
const ESTIMATED_P2PKH_INPUT_BYTES: usize = 148;
/// Typical single-output consolidation transaction fixed overhead in bytes.
const ESTIMATED_CONSOLIDATION_OVERHEAD_BYTES: usize = 44;

/// FluxNode collateral tier classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CollateralTier {
    Cumulus,
    Nimbus,
    Stratus,
}

impl CollateralTier {
    /// Classifies an exact zatoshi output amount as a FluxNode v2 collateral tier.
    pub fn from_amount(value_zat: i64) -> Option<Self> {
        match value_zat {
            CUMULUS_COLLATERAL_ZAT => Some(Self::Cumulus),
            NIMBUS_COLLATERAL_ZAT => Some(Self::Nimbus),
            STRATUS_COLLATERAL_ZAT => Some(Self::Stratus),
            _ => None,
        }
    }

    /// Maps a consensus FluxNode tier code (`1=Cumulus`, `2=Nimbus`, `3=Stratus`).
    pub fn from_tier_code(tier: u8) -> Option<Self> {
        match tier {
            1 => Some(Self::Cumulus),
            2 => Some(Self::Nimbus),
            3 => Some(Self::Stratus),
            _ => None,
        }
    }

    pub fn amount_zat(self) -> i64 {
        match self {
            Self::Cumulus => CUMULUS_COLLATERAL_ZAT,
            Self::Nimbus => NIMBUS_COLLATERAL_ZAT,
            Self::Stratus => STRATUS_COLLATERAL_ZAT,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cumulus => "cumulus",
            Self::Nimbus => "nimbus",
            Self::Stratus => "stratus",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cumulus => "Cumulus",
            Self::Nimbus => "Nimbus",
            Self::Stratus => "Stratus",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Cumulus => "[CUMULUS]",
            Self::Nimbus => "[NIMBUS]",
            Self::Stratus => "[STRATUS]",
        }
    }
}

/// On-chain deterministic FluxNode registration summary for a collateral outpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActiveFluxNodeInfo {
    pub tier: Option<CollateralTier>,
    pub status: FluxnodeStatus,
}

impl ActiveFluxNodeInfo {
    pub fn status_label(self) -> &'static str {
        match self.status {
            FluxnodeStatus::Started => "started",
            FluxnodeStatus::DosProtection => "dos",
            FluxnodeStatus::Confirmed => "confirmed",
        }
    }
}

/// Distinguishes actively registered FluxNode collaterals from exact-tier-amount outputs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CollateralKind {
    /// OutPoint is actively registered in `ChainState`'s deterministic FluxNode list.
    ActiveFluxNodeCollateral {
        tier: Option<CollateralTier>,
        status: FluxnodeStatus,
    },
    /// OutPoint is not currently in the deterministic FluxNode list, but its exact
    /// zatoshi amount matches a FluxNode collateral tier (1,000 / 12,500 / 40,000 FLUX).
    ExactTierAmountCollateral { tier: CollateralTier },
}

impl CollateralKind {
    pub fn tier(self) -> Option<CollateralTier> {
        match self {
            Self::ActiveFluxNodeCollateral { tier, .. } => tier,
            Self::ExactTierAmountCollateral { tier } => Some(tier),
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::ActiveFluxNodeCollateral { .. })
    }

    pub fn kind_code(self) -> &'static str {
        match self {
            Self::ActiveFluxNodeCollateral { .. } => "active_fluxnode",
            Self::ExactTierAmountCollateral { .. } => "exact_tier_amount",
        }
    }
}

/// Classifies a UTXO as an active FluxNode collateral or an exact-tier-amount collateral.
pub fn classify_collateral(
    value_zat: i64,
    active_fluxnode: Option<ActiveFluxNodeInfo>,
) -> Option<CollateralKind> {
    if let Some(info) = active_fluxnode {
        let tier = info.tier.or_else(|| CollateralTier::from_amount(value_zat));
        return Some(CollateralKind::ActiveFluxNodeCollateral {
            tier,
            status: info.status,
        });
    }
    CollateralTier::from_amount(value_zat)
        .map(|tier| CollateralKind::ExactTierAmountCollateral { tier })
}

/// Queries `ChainState` for an active deterministic FluxNode record matching `outpoint`.
pub fn lookup_active_fluxnode<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    outpoint: &OutPoint,
) -> Result<Option<ActiveFluxNodeInfo>, ChainStateError> {
    Ok(chainstate
        .fluxnode_record(outpoint)?
        .map(|record| ActiveFluxNodeInfo {
            tier: CollateralTier::from_tier_code(record.tier)
                .or_else(|| CollateralTier::from_amount(record.collateral_value)),
            status: record.status,
        }))
}

/// Canonical string-serialized key for an `OutPoint` (`"<txid_hex>:<vout>"`).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct OutPointKey(String);

impl OutPointKey {
    pub fn from_outpoint(outpoint: &OutPoint) -> Self {
        Self(format!(
            "{}:{}",
            hash256_to_hex(&outpoint.hash),
            outpoint.index
        ))
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let (txid_hex, vout_str) = raw.split_once(':')?;
        if txid_hex.len() != 64 {
            return None;
        }
        let hash = hash256_from_hex(txid_hex).ok()?;
        let index = vout_str.parse::<u32>().ok()?;
        Some(Self::from_outpoint(&OutPoint { hash, index }))
    }

    pub fn to_outpoint(&self) -> Option<OutPoint> {
        let (txid_hex, vout_str) = self.0.split_once(':')?;
        let hash = hash256_from_hex(txid_hex).ok()?;
        let index = vout_str.parse::<u32>().ok()?;
        Some(OutPoint { hash, index })
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for OutPointKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for OutPointKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for OutPointKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid outpoint key '{raw}'")))
    }
}

/// Persistent metadata for a manually locked outpoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LockEntry {
    pub reason: String,
    pub locked_at_unix: u64,
}

/// Why a UTXO is currently excluded from automatic coin selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LockReason {
    Manual {
        reason: String,
        locked_at_unix: u64,
    },
    ActiveFluxNodeCollateral {
        tier: Option<CollateralTier>,
        status: FluxnodeStatus,
    },
    ExactTierAmountCollateral {
        tier: CollateralTier,
    },
}

impl LockReason {
    pub fn is_manual(&self) -> bool {
        matches!(self, Self::Manual { .. })
    }

    pub fn is_collateral(&self) -> bool {
        matches!(
            self,
            Self::ActiveFluxNodeCollateral { .. } | Self::ExactTierAmountCollateral { .. }
        )
    }

    pub fn is_active_fluxnode(&self) -> bool {
        matches!(self, Self::ActiveFluxNodeCollateral { .. })
    }

    pub fn collateral_tier(&self) -> Option<CollateralTier> {
        match self {
            Self::Manual { .. } => None,
            Self::ActiveFluxNodeCollateral { tier, .. } => *tier,
            Self::ExactTierAmountCollateral { tier } => Some(*tier),
        }
    }

    pub fn locked_at_unix(&self) -> Option<u64> {
        match self {
            Self::Manual { locked_at_unix, .. } => Some(*locked_at_unix),
            _ => None,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Manual { .. } => "manual",
            Self::ActiveFluxNodeCollateral { .. } => "active_fluxnode_collateral",
            Self::ExactTierAmountCollateral { .. } => "exact_tier_amount_collateral",
        }
    }

    pub fn description(&self) -> String {
        match self {
            Self::Manual { reason, .. } => {
                if reason.trim().is_empty() {
                    "manually locked".to_string()
                } else {
                    reason.clone()
                }
            }
            Self::ActiveFluxNodeCollateral { tier, status } => {
                let status_label = match status {
                    FluxnodeStatus::Started => "started",
                    FluxnodeStatus::DosProtection => "dos",
                    FluxnodeStatus::Confirmed => "confirmed",
                };
                match tier {
                    Some(tier) => format!(
                        "active {} FluxNode collateral ({status_label})",
                        tier.label()
                    ),
                    None => format!("active FluxNode collateral ({status_label})"),
                }
            }
            Self::ExactTierAmountCollateral { tier } => {
                let flux_whole = tier.amount_zat() / COIN;
                format!(
                    "exact {} collateral amount ({flux_whole} FLUX)",
                    tier.label()
                )
            }
        }
    }
}

/// UTXO view consumed by `CoinControlStore` filtering, listing, and fragmentation analysis.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoinControlUtxo {
    pub outpoint: OutPoint,
    pub value: i64,
    pub confirmations: i32,
    pub is_coinbase: bool,
    pub address: Option<String>,
    pub spendable_keys: bool,
    pub active_fluxnode: Option<ActiveFluxNodeInfo>,
}

impl CoinControlUtxo {
    pub fn is_mature(&self) -> bool {
        !self.is_coinbase || self.confirmations >= COINBASE_MATURITY
    }
}

/// Entry returned by `CoinControlStore::list_locked`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LockedUtxoEntry {
    pub outpoint: OutPoint,
    pub reason: LockReason,
    pub value_zat: Option<i64>,
    pub collateral_tier: Option<CollateralTier>,
    pub active_fluxnode: bool,
}

/// Coin selection controls for transparent wallet spending paths.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CoinSelectionOptions {
    /// Explicit manual coin control input set. When `Some`, only these outpoints may be chosen.
    pub selected_inputs: Option<Vec<OutPoint>>,
    /// When `false` (default), locked and auto-protected collateral UTXOs are never spent.
    pub allow_locked: bool,
    /// When `true`, prefer spending smaller spendable UTXOs first to reduce fragmentation.
    pub prefer_consolidate: bool,
}

/// Summary of wallet UTXO health, lock exposure, and consolidation cost estimate.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct UtxoHealthReport {
    pub total_utxos: usize,
    pub spendable_count: usize,
    pub locked_count: usize,
    pub manual_locked_count: usize,
    pub collateral_count: usize,
    pub active_collateral_count: usize,
    pub exact_amount_collateral_count: usize,
    pub dust_count: usize,
    pub small_utxo_count: usize,
    pub spendable_balance_zat: i64,
    pub locked_balance_zat: i64,
    pub collateral_balance_zat: i64,
    pub dust_balance_zat: i64,
    pub small_utxo_balance_zat: i64,
    pub consolidatable_count: usize,
    pub consolidation_estimated_bytes: usize,
    pub consolidation_estimated_fee_zat: i64,
}

fn default_store_version() -> u32 {
    COIN_CONTROL_STORE_VERSION
}

fn default_auto_lock_collaterals() -> bool {
    true
}

fn current_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn coin_control_path(data_dir: &Path) -> PathBuf {
    data_dir.join(COIN_CONTROL_FILE_NAME)
}

/// Persistent coin-control and FluxNode collateral protection state stored in `coin_control.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CoinControlStore {
    #[serde(default = "default_store_version")]
    pub version: u32,
    #[serde(default = "default_auto_lock_collaterals")]
    pub auto_lock_collaterals: bool,
    #[serde(default)]
    pub manual_locks: BTreeMap<OutPointKey, LockEntry>,
    #[serde(default)]
    pub explicit_collateral_unlocks: BTreeSet<OutPointKey>,
}

impl Default for CoinControlStore {
    fn default() -> Self {
        Self {
            version: COIN_CONTROL_STORE_VERSION,
            auto_lock_collaterals: true,
            manual_locks: BTreeMap::new(),
            explicit_collateral_unlocks: BTreeSet::new(),
        }
    }
}

impl CoinControlStore {
    /// Loads `<data_dir>/coin_control.json`, returning defaults when the file does not exist yet.
    pub fn load_or_default(data_dir: &Path) -> Result<Self, std::io::Error> {
        let path = coin_control_path(data_dir);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let store: Self = serde_json::from_slice(&bytes).map_err(|err| {
            std::io::Error::new(
                ErrorKind::InvalidData,
                format!("failed to parse {}: {err}", COIN_CONTROL_FILE_NAME),
            )
        })?;
        if store.version == 0 || store.version > COIN_CONTROL_STORE_VERSION {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "unsupported {} version {}",
                    COIN_CONTROL_FILE_NAME, store.version
                ),
            ));
        }
        Ok(store)
    }

    /// Atomically persists `<data_dir>/coin_control.json` with `0o600` permissions.
    pub fn save(&self, data_dir: &Path) -> Result<(), std::io::Error> {
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|err| {
            std::io::Error::new(
                ErrorKind::InvalidData,
                format!("failed to serialize {}: {err}", COIN_CONTROL_FILE_NAME),
            )
        })?;
        bytes.push(b'\n');
        write_private_file_atomic(&coin_control_path(data_dir), &bytes)
    }

    /// Checks whether `outpoint` is locked using an active-FluxNode boolean predicate.
    pub fn is_locked<F>(
        &self,
        outpoint: &OutPoint,
        value_zat: i64,
        is_active_fn: F,
    ) -> Option<LockReason>
    where
        F: FnOnce(&OutPoint) -> bool,
    {
        self.is_locked_with_info(outpoint, value_zat, |op| {
            if is_active_fn(op) {
                Some(ActiveFluxNodeInfo {
                    tier: CollateralTier::from_amount(value_zat),
                    status: FluxnodeStatus::Confirmed,
                })
            } else {
                None
            }
        })
    }

    /// Checks whether `outpoint` is locked with full on-chain FluxNode metadata.
    pub fn is_locked_with_info<F>(
        &self,
        outpoint: &OutPoint,
        value_zat: i64,
        active_info_fn: F,
    ) -> Option<LockReason>
    where
        F: FnOnce(&OutPoint) -> Option<ActiveFluxNodeInfo>,
    {
        let key = OutPointKey::from_outpoint(outpoint);
        let explicitly_unlocked = self.explicit_collateral_unlocks.contains(&key);
        let active_info = if self.auto_lock_collaterals && !explicitly_unlocked {
            active_info_fn(outpoint)
        } else {
            None
        };

        if let Some(info) = active_info {
            let tier = info.tier.or_else(|| CollateralTier::from_amount(value_zat));
            return Some(LockReason::ActiveFluxNodeCollateral {
                tier,
                status: info.status,
            });
        }

        if let Some(entry) = self.manual_locks.get(&key) {
            return Some(LockReason::Manual {
                reason: entry.reason.clone(),
                locked_at_unix: entry.locked_at_unix,
            });
        }

        if self.auto_lock_collaterals && !explicitly_unlocked {
            if let Some(tier) = CollateralTier::from_amount(value_zat) {
                return Some(LockReason::ExactTierAmountCollateral { tier });
            }
        }

        None
    }

    /// Manually locks an outpoint and clears any prior explicit collateral unlock override.
    pub fn lock_outpoint(&mut self, outpoint: &OutPoint, reason: impl Into<String>) -> bool {
        self.lock_outpoint_at(outpoint, reason, current_unix_seconds())
    }

    pub fn lock_outpoint_at(
        &mut self,
        outpoint: &OutPoint,
        reason: impl Into<String>,
        locked_at_unix: u64,
    ) -> bool {
        let key = OutPointKey::from_outpoint(outpoint);
        let cleared_override = self.explicit_collateral_unlocks.remove(&key);
        let reason_str = reason.into();
        let entry = LockEntry {
            reason: if reason_str.trim().is_empty() {
                "manual lock".to_string()
            } else {
                reason_str
            },
            locked_at_unix,
        };
        let changed_manual = self
            .manual_locks
            .get(&key)
            .is_none_or(|existing| existing.reason != entry.reason);
        self.manual_locks.insert(key, entry);
        cleared_override || changed_manual
    }

    /// Re-engages auto-lock protection for a collateral outpoint that was explicitly unlocked,
    /// without adding a redundant manual lock entry when `auto_lock_collaterals` is enabled.
    pub fn relock_collateral(&mut self, outpoint: &OutPoint) -> bool {
        let key = OutPointKey::from_outpoint(outpoint);
        if self.auto_lock_collaterals {
            let removed = self.explicit_collateral_unlocks.remove(&key);
            if removed {
                return true;
            }
        }
        self.lock_outpoint(outpoint, "collateral lock")
    }

    /// Unlocks a specific outpoint.
    ///
    /// When `record_collateral_override` is `true`, records the outpoint in
    /// `explicit_collateral_unlocks` so auto-lock respects the operator's explicit intent while
    /// keeping all other collaterals protected.
    pub fn unlock_outpoint(
        &mut self,
        outpoint: &OutPoint,
        record_collateral_override: bool,
    ) -> bool {
        let key = OutPointKey::from_outpoint(outpoint);
        let removed_manual = self.manual_locks.remove(&key).is_some();
        let added_override = if record_collateral_override {
            self.explicit_collateral_unlocks.insert(key)
        } else {
            false
        };
        removed_manual || added_override
    }

    /// Clears all manual locks while preserving auto-lock protection for collaterals.
    pub fn unlock_all_manual(&mut self) -> bool {
        if self.manual_locks.is_empty() {
            return false;
        }
        self.manual_locks.clear();
        true
    }

    /// Returns all manual lock outpoints in deterministic order.
    pub fn manual_locked_outpoints(&self) -> Vec<OutPoint> {
        let mut out: Vec<OutPoint> = self
            .manual_locks
            .keys()
            .filter_map(OutPointKey::to_outpoint)
            .collect();
        out.sort_by(|a, b| a.hash.cmp(&b.hash).then_with(|| a.index.cmp(&b.index)));
        out
    }

    /// Lists every locked outpoint across manual locks and auto-protected wallet collaterals.
    pub fn list_locked(&self, wallet_utxos: &[CoinControlUtxo]) -> Vec<LockedUtxoEntry> {
        let mut by_key: BTreeMap<OutPointKey, LockedUtxoEntry> = BTreeMap::new();

        for utxo in wallet_utxos {
            if let Some(reason) =
                self.is_locked_with_info(&utxo.outpoint, utxo.value, |_| utxo.active_fluxnode)
            {
                let key = OutPointKey::from_outpoint(&utxo.outpoint);
                let collateral = classify_collateral(utxo.value, utxo.active_fluxnode);
                by_key.insert(
                    key,
                    LockedUtxoEntry {
                        outpoint: utxo.outpoint.clone(),
                        reason,
                        value_zat: Some(utxo.value),
                        collateral_tier: collateral.and_then(CollateralKind::tier),
                        active_fluxnode: collateral.is_some_and(CollateralKind::is_active),
                    },
                );
            }
        }

        for (key, entry) in &self.manual_locks {
            if by_key.contains_key(key) {
                continue;
            }
            let Some(outpoint) = key.to_outpoint() else {
                continue;
            };
            by_key.insert(
                key.clone(),
                LockedUtxoEntry {
                    outpoint,
                    reason: LockReason::Manual {
                        reason: entry.reason.clone(),
                        locked_at_unix: entry.locked_at_unix,
                    },
                    value_zat: None,
                    collateral_tier: None,
                    active_fluxnode: false,
                },
            );
        }

        let mut out: Vec<LockedUtxoEntry> = by_key.into_values().collect();
        out.sort_by(|a, b| {
            a.outpoint
                .hash
                .cmp(&b.outpoint.hash)
                .then_with(|| a.outpoint.index.cmp(&b.outpoint.index))
        });
        out
    }

    /// Filters wallet UTXOs down to spendable coin-selection candidates according to `options`.
    ///
    /// Returned candidates are ordered in selection priority (first item is preferred first):
    /// - When `options.prefer_consolidate` is `true`, smallest spendable UTXOs come first.
    /// - When `options.prefer_consolidate` is `false`, largest spendable UTXOs come first.
    pub fn filter_spendable_utxos(
        &self,
        utxos: &[CoinControlUtxo],
        minconf: i32,
        options: &CoinSelectionOptions,
    ) -> Vec<CoinControlUtxo> {
        let selected_set: Option<HashSet<OutPoint>> = options
            .selected_inputs
            .as_ref()
            .map(|inputs| inputs.iter().cloned().collect());

        let mut filtered: Vec<CoinControlUtxo> = utxos
            .iter()
            .filter(|utxo| {
                if let Some(selected) = selected_set.as_ref() {
                    if !selected.contains(&utxo.outpoint) {
                        return false;
                    }
                }
                if !utxo.spendable_keys || utxo.value <= 0 {
                    return false;
                }
                if !utxo.is_mature() || utxo.confirmations < minconf {
                    return false;
                }
                if !options.allow_locked
                    && self
                        .is_locked_with_info(&utxo.outpoint, utxo.value, |_| utxo.active_fluxnode)
                        .is_some()
                {
                    return false;
                }
                true
            })
            .cloned()
            .collect();

        if options.prefer_consolidate {
            filtered.sort_by(|a, b| {
                a.value
                    .cmp(&b.value)
                    .then_with(|| b.confirmations.cmp(&a.confirmations))
                    .then_with(|| a.outpoint.hash.cmp(&b.outpoint.hash))
                    .then_with(|| a.outpoint.index.cmp(&b.outpoint.index))
            });
        } else {
            filtered.sort_by(|a, b| {
                b.value
                    .cmp(&a.value)
                    .then_with(|| b.confirmations.cmp(&a.confirmations))
                    .then_with(|| a.outpoint.hash.cmp(&b.outpoint.hash))
                    .then_with(|| a.outpoint.index.cmp(&b.outpoint.index))
            });
        }

        filtered
    }

    /// Analyzes UTXO fragmentation, lock exposure, dust, and consolidation cost using the
    /// default relay fee rate (1,000 zat/kB).
    pub fn analyze_fragmentation(&self, utxos: &[CoinControlUtxo]) -> UtxoHealthReport {
        self.analyze_fragmentation_with_fee_rate(utxos, DEFAULT_CONSOLIDATION_FEE_PER_KB)
    }

    /// Analyzes UTXO fragmentation, lock exposure, dust, and consolidation cost at `fee_per_kb`.
    pub fn analyze_fragmentation_with_fee_rate(
        &self,
        utxos: &[CoinControlUtxo],
        fee_per_kb: i64,
    ) -> UtxoHealthReport {
        let mut report = UtxoHealthReport {
            total_utxos: utxos.len(),
            ..UtxoHealthReport::default()
        };

        for utxo in utxos {
            let collateral = classify_collateral(utxo.value, utxo.active_fluxnode);
            if let Some(kind) = collateral {
                report.collateral_count += 1;
                report.collateral_balance_zat =
                    report.collateral_balance_zat.saturating_add(utxo.value);
                match kind {
                    CollateralKind::ActiveFluxNodeCollateral { .. } => {
                        report.active_collateral_count += 1;
                    }
                    CollateralKind::ExactTierAmountCollateral { .. } => {
                        report.exact_amount_collateral_count += 1;
                    }
                }
            }

            let lock_reason =
                self.is_locked_with_info(&utxo.outpoint, utxo.value, |_| utxo.active_fluxnode);
            if let Some(reason) = &lock_reason {
                report.locked_count += 1;
                report.locked_balance_zat = report.locked_balance_zat.saturating_add(utxo.value);
                if reason.is_manual() {
                    report.manual_locked_count += 1;
                }
            } else if utxo.spendable_keys && utxo.value > 0 && utxo.is_mature() {
                report.spendable_count += 1;
                report.spendable_balance_zat =
                    report.spendable_balance_zat.saturating_add(utxo.value);
            }

            let is_dust = utxo.value > 0 && utxo.value <= DEFAULT_DUST_THRESHOLD_ZAT;
            let is_small =
                utxo.value > DEFAULT_DUST_THRESHOLD_ZAT && utxo.value < SMALL_UTXO_THRESHOLD_ZAT;
            if is_dust {
                report.dust_count += 1;
                report.dust_balance_zat = report.dust_balance_zat.saturating_add(utxo.value);
            } else if is_small {
                report.small_utxo_count += 1;
                report.small_utxo_balance_zat =
                    report.small_utxo_balance_zat.saturating_add(utxo.value);
            }

            if lock_reason.is_none()
                && collateral.is_none()
                && utxo.spendable_keys
                && utxo.is_mature()
                && utxo.value > 0
                && utxo.value < SMALL_UTXO_THRESHOLD_ZAT
            {
                report.consolidatable_count += 1;
            }
        }

        if report.consolidatable_count >= 2 {
            let bytes = ESTIMATED_CONSOLIDATION_OVERHEAD_BYTES.saturating_add(
                report
                    .consolidatable_count
                    .saturating_mul(ESTIMATED_P2PKH_INPUT_BYTES),
            );
            let effective_rate = fee_per_kb.max(DEFAULT_CONSOLIDATION_FEE_PER_KB);
            let bytes_i64 = i64::try_from(bytes).unwrap_or(i64::MAX);
            let est_fee = bytes_i64
                .saturating_mul(effective_rate)
                .saturating_add(999)
                .saturating_div(1_000)
                .max(effective_rate);
            report.consolidation_estimated_bytes = bytes;
            report.consolidation_estimated_fee_zat = est_fee;
        }

        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_outpoint(tag: u8, index: u32) -> OutPoint {
        OutPoint {
            hash: [tag; 32],
            index,
        }
    }

    fn make_utxo(
        tag: u8,
        index: u32,
        value: i64,
        confirmations: i32,
        active_fluxnode: Option<ActiveFluxNodeInfo>,
    ) -> CoinControlUtxo {
        CoinControlUtxo {
            outpoint: sample_outpoint(tag, index),
            value,
            confirmations,
            is_coinbase: false,
            address: Some(format!("t1sample{tag:02x}")),
            spendable_keys: true,
            active_fluxnode,
        }
    }

    #[test]
    fn collateral_tier_detection_covers_exact_amounts_and_active_fluxnodes() {
        assert_eq!(
            CollateralTier::from_amount(CUMULUS_COLLATERAL_ZAT),
            Some(CollateralTier::Cumulus)
        );
        assert_eq!(
            CollateralTier::from_amount(NIMBUS_COLLATERAL_ZAT),
            Some(CollateralTier::Nimbus)
        );
        assert_eq!(
            CollateralTier::from_amount(STRATUS_COLLATERAL_ZAT),
            Some(CollateralTier::Stratus)
        );
        assert_eq!(CollateralTier::from_amount(999 * COIN), None);
        assert_eq!(CollateralTier::from_amount(1_000 * COIN + 1), None);

        assert_eq!(
            classify_collateral(CUMULUS_COLLATERAL_ZAT, None),
            Some(CollateralKind::ExactTierAmountCollateral {
                tier: CollateralTier::Cumulus
            })
        );

        let active = ActiveFluxNodeInfo {
            tier: Some(CollateralTier::Nimbus),
            status: FluxnodeStatus::Confirmed,
        };
        assert_eq!(
            classify_collateral(NIMBUS_COLLATERAL_ZAT, Some(active)),
            Some(CollateralKind::ActiveFluxNodeCollateral {
                tier: Some(CollateralTier::Nimbus),
                status: FluxnodeStatus::Confirmed,
            })
        );

        // Legacy v1 active FluxNode collateral (e.g. 10,000 FLUX) is still classified as active.
        let legacy_active = ActiveFluxNodeInfo {
            tier: Some(CollateralTier::Cumulus),
            status: FluxnodeStatus::Started,
        };
        assert_eq!(
            classify_collateral(10_000 * COIN, Some(legacy_active)),
            Some(CollateralKind::ActiveFluxNodeCollateral {
                tier: Some(CollateralTier::Cumulus),
                status: FluxnodeStatus::Started,
            })
        );
    }

    #[test]
    fn auto_lock_protects_all_tiers_and_respects_explicit_unlock_overrides() {
        let mut store = CoinControlStore::default();
        assert!(store.auto_lock_collaterals);

        let cumulus = sample_outpoint(0x01, 0);
        let nimbus = sample_outpoint(0x02, 0);
        let stratus = sample_outpoint(0x03, 0);
        let regular = sample_outpoint(0x04, 1);

        assert_eq!(
            store.is_locked(&cumulus, CUMULUS_COLLATERAL_ZAT, |_| false),
            Some(LockReason::ExactTierAmountCollateral {
                tier: CollateralTier::Cumulus
            })
        );
        assert_eq!(
            store.is_locked(&nimbus, NIMBUS_COLLATERAL_ZAT, |_| true),
            Some(LockReason::ActiveFluxNodeCollateral {
                tier: Some(CollateralTier::Nimbus),
                status: FluxnodeStatus::Confirmed,
            })
        );
        assert_eq!(
            store.is_locked(&stratus, STRATUS_COLLATERAL_ZAT, |_| false),
            Some(LockReason::ExactTierAmountCollateral {
                tier: CollateralTier::Stratus
            })
        );
        assert_eq!(store.is_locked(&regular, 5 * COIN, |_| false), None);

        // Explicit unlock overrides only the targeted collateral; others remain protected.
        assert!(store.unlock_outpoint(&cumulus, true));
        assert_eq!(
            store.is_locked(&cumulus, CUMULUS_COLLATERAL_ZAT, |_| false),
            None
        );
        assert!(store
            .is_locked(&nimbus, NIMBUS_COLLATERAL_ZAT, |_| true)
            .is_some());
        assert!(store
            .is_locked(&stratus, STRATUS_COLLATERAL_ZAT, |_| false)
            .is_some());

        // Locking a regular UTXO and calling unlock_all_manual unlocks only the regular UTXO.
        store.lock_outpoint(&regular, "reserve");
        assert!(store.is_locked(&regular, 5 * COIN, |_| false).is_some());
        store.unlock_all_manual();
        assert_eq!(store.is_locked(&regular, 5 * COIN, |_| false), None);
        assert!(store
            .is_locked(&nimbus, NIMBUS_COLLATERAL_ZAT, |_| true)
            .is_some());
        assert!(store
            .is_locked(&stratus, STRATUS_COLLATERAL_ZAT, |_| false)
            .is_some());

        // Re-locking cumulus clears its explicit unlock override.
        assert!(store.relock_collateral(&cumulus));
        assert_eq!(
            store.is_locked(&cumulus, CUMULUS_COLLATERAL_ZAT, |_| false),
            Some(LockReason::ExactTierAmountCollateral {
                tier: CollateralTier::Cumulus
            })
        );
    }

    #[test]
    fn coin_control_store_persists_atomically_with_0600_and_reloads() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fluxd-coin-control-test-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let mut store = CoinControlStore::default();
        let locked_op = sample_outpoint(0xaa, 2);
        let unlocked_collat = sample_outpoint(0xbb, 0);

        store.lock_outpoint_at(&locked_op, "cold savings", 1_700_000_000);
        store.unlock_outpoint(&unlocked_collat, true);
        store.save(&dir).expect("save coin_control.json");

        let path = coin_control_path(&dir);
        assert!(path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "coin_control.json must have 0600 permissions");
        }

        let reloaded = CoinControlStore::load_or_default(&dir).expect("reload");
        assert_eq!(reloaded, store);
        assert!(reloaded.auto_lock_collaterals);
        assert_eq!(reloaded.manual_locked_outpoints(), vec![locked_op]);
        assert_eq!(
            reloaded.is_locked(&unlocked_collat, CUMULUS_COLLATERAL_ZAT, |_| false),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_spendable_and_fragmentation_analyzer_work_accurately() {
        let mut store = CoinControlStore::default();
        let manual_locked = sample_outpoint(0x10, 0);
        store.lock_outpoint(&manual_locked, "hold");

        let utxos = vec![
            make_utxo(
                0x01,
                0,
                CUMULUS_COLLATERAL_ZAT,
                200,
                Some(ActiveFluxNodeInfo {
                    tier: Some(CollateralTier::Cumulus),
                    status: FluxnodeStatus::Confirmed,
                }),
            ),
            make_utxo(0x02, 0, NIMBUS_COLLATERAL_ZAT, 50, None),
            make_utxo(0x10, 0, 10 * COIN, 12, None),
            make_utxo(0x20, 0, 500, 8, None),        // dust
            make_utxo(0x21, 0, 20_000_000, 6, None), // small (0.2 FLUX)
            make_utxo(0x22, 0, 50_000_000, 5, None), // small (0.5 FLUX)
            make_utxo(0x23, 0, 25 * COIN, 3, None),  // regular spendable
        ];

        let report = store.analyze_fragmentation(&utxos);
        assert_eq!(report.total_utxos, 7);
        assert_eq!(report.collateral_count, 2);
        assert_eq!(report.active_collateral_count, 1);
        assert_eq!(report.exact_amount_collateral_count, 1);
        assert_eq!(report.locked_count, 3);
        assert_eq!(report.manual_locked_count, 1);
        assert_eq!(report.spendable_count, 4);
        assert_eq!(report.dust_count, 1);
        assert_eq!(report.small_utxo_count, 2);
        assert_eq!(report.consolidatable_count, 3);
        assert!(report.consolidation_estimated_bytes > 0);
        assert!(report.consolidation_estimated_fee_zat >= DEFAULT_CONSOLIDATION_FEE_PER_KB);
        assert_eq!(
            report.locked_balance_zat,
            CUMULUS_COLLATERAL_ZAT + NIMBUS_COLLATERAL_ZAT + 10 * COIN
        );
        assert_eq!(
            report.spendable_balance_zat,
            500 + 20_000_000 + 50_000_000 + 25 * COIN
        );

        // Default selection prefers largest unlocked spendable first.
        let largest_first =
            store.filter_spendable_utxos(&utxos, 1, &CoinSelectionOptions::default());
        assert_eq!(largest_first.len(), 4);
        assert_eq!(largest_first[0].outpoint, sample_outpoint(0x23, 0));
        assert_eq!(largest_first[3].outpoint, sample_outpoint(0x20, 0));

        // Prefer consolidate puts smallest spendable UTXOs first.
        let smallest_first = store.filter_spendable_utxos(
            &utxos,
            1,
            &CoinSelectionOptions {
                prefer_consolidate: true,
                ..CoinSelectionOptions::default()
            },
        );
        assert_eq!(smallest_first[0].outpoint, sample_outpoint(0x20, 0));
        assert_eq!(smallest_first[3].outpoint, sample_outpoint(0x23, 0));

        // Explicit manual selection excludes locked UTXOs unless allow_locked=true.
        let manual_selected = store.filter_spendable_utxos(
            &utxos,
            1,
            &CoinSelectionOptions {
                selected_inputs: Some(vec![sample_outpoint(0x21, 0), sample_outpoint(0x01, 0)]),
                allow_locked: false,
                prefer_consolidate: false,
            },
        );
        assert_eq!(manual_selected.len(), 1);
        assert_eq!(manual_selected[0].outpoint, sample_outpoint(0x21, 0));
    }
}
