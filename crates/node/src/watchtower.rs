//! FluxNode Fleet Watchtower, deterministic PoN payout predictor, and alert engine.
//!
//! Evaluates watched FluxNodes directly against local `ChainState` deterministic FluxNode
//! records, DOS entries, and block headers (zero external APIs). Tracks per-node status
//! transitions, queue rank, payout ETA, and confirmation TTL, and dispatches alerts
//! asynchronously to an optional webhook with strict fail-closed Tor/proxy privacy protection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{bounded, Sender, TrySendError};
use fluxd_chainstate::state::ChainState;
use fluxd_consensus::constants::{
    FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1, FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2,
    FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3, FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4,
    FLUXNODE_DOS_REMOVE_AMOUNT, FLUXNODE_DOS_REMOVE_AMOUNT_V2, FLUXNODE_START_TX_EXPIRATION_HEIGHT,
    FLUXNODE_START_TX_EXPIRATION_HEIGHT_V2,
};
use fluxd_consensus::money::COIN;
use fluxd_consensus::params::{hash256_from_hex, ChainParams, ConsensusParams, Network};
use fluxd_consensus::upgrades::{network_upgrade_active, UpgradeIndex};
use fluxd_consensus::{block_subsidy, fluxnode_subsidy};
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus};
use fluxd_primitives::address::{address_to_script_pubkey, script_pubkey_to_address};
use fluxd_primitives::block::BlockHeader;
use fluxd_primitives::hash::hash160;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_storage::KeyValueStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{watch, Notify};

use crate::p2p::sanitize_terminal_text;
use crate::stats::hash256_to_hex;
use crate::wallet::write_private_file_atomic;

pub const WATCHTOWER_FILE_NAME: &str = "watchtower.json";
pub const DEFAULT_CONFIRM_WARN_BLOCKS: u32 = 60;
pub const DEFAULT_ALERT_COOLDOWN_SECS: u64 = 300;
pub const MAX_RECENT_ALERTS: usize = 100;
pub const WATCHTOWER_TICK_INTERVAL_SECS: u64 = 15;

const WATCHTOWER_FILE_VERSION: u32 = 1;
const WEBHOOK_TIMEOUT_SECS: u64 = 5;
const WEBHOOK_QUEUE_CAPACITY: usize = 64;
const MAX_WEBHOOK_RESPONSE_BYTES: usize = 4 * 1024;
const MAX_WEBHOOK_RESPONSE_HEADERS_BYTES: usize = 16 * 1024;
const MAX_WEBHOOK_STATUS_LINE_BYTES: usize = 1024;
const MAX_PON_MINT_SCAN_BACK: i32 = 64;
const MAX_LABEL_LEN: usize = 64;

/// FluxNode tier classification for watchtower snapshots and alerts.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WatchTier {
    Cumulus,
    Nimbus,
    Stratus,
    Unknown,
}

impl WatchTier {
    pub fn from_tier_id(tier: u8) -> Self {
        match tier {
            1 => Self::Cumulus,
            2 => Self::Nimbus,
            3 => Self::Stratus,
            _ => Self::Unknown,
        }
    }

    pub fn tier_id(self) -> Option<u8> {
        match self {
            Self::Cumulus => Some(1),
            Self::Nimbus => Some(2),
            Self::Stratus => Some(3),
            Self::Unknown => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cumulus => "CUMULUS",
            Self::Nimbus => "NIMBUS",
            Self::Stratus => "STRATUS",
            Self::Unknown => "UNKNOWN",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Cumulus => "CUM",
            Self::Nimbus => "NIM",
            Self::Stratus => "STR",
            Self::Unknown => "UNK",
        }
    }
}

/// Live deterministic status of a watched FluxNode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum WatchNodeStatus {
    Confirmed,
    Started,
    Dos,
    Missing,
}

impl WatchNodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "CONFIRMED",
            Self::Started => "STARTED",
            Self::Dos => "DOS",
            Self::Missing => "MISSING",
        }
    }
}

/// Target selector type for a watched FluxNode.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WatchTargetKind {
    Collateral(OutPoint),
    Ip { host: String, port: Option<u16> },
    PaymentAddress(String),
}

impl WatchTargetKind {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Collateral(_) => "collateral",
            Self::Ip { .. } => "ip",
            Self::PaymentAddress(_) => "payment_address",
        }
    }

    pub fn canonical_key(&self) -> String {
        match self {
            Self::Collateral(outpoint) => {
                format!("{}:{}", hash256_to_hex(&outpoint.hash), outpoint.index)
            }
            Self::Ip { host, port } => match port {
                Some(port) if host.contains(':') => format!("[{host}]:{port}"),
                Some(port) => format!("{host}:{port}"),
                None => host.clone(),
            },
            Self::PaymentAddress(addr) => addr.clone(),
        }
    }
}

/// Origin of a watched FluxNode entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchTargetSource {
    Config,
    Persisted,
}

impl WatchTargetSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Persisted => "persisted",
        }
    }
}

/// Parsed operator watch target (`collateral`, `ip[:port]`, or `payment_address`) with optional label.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchTarget {
    pub kind: WatchTargetKind,
    pub label: Option<String>,
    pub source: WatchTargetSource,
}

impl WatchTarget {
    /// Parses a watch specification string:
    /// - `<txid>:<vout>`
    /// - `<ip>` or `<ip>:<port>` (IPv4, bracketed IPv6, bare IPv6, or `.onion[:port]`)
    /// - `<t-address>` (`t1...`, `t3...`, `tm...`, `t2...`)
    /// - Optional friendly label prefix: `<label>=<spec>`
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("watch target cannot be empty".to_string());
        }
        let (label, spec) = if let Some((raw_label, raw_spec)) = trimmed.split_once('=') {
            let clean_label = validate_label(raw_label)?;
            (Some(clean_label), raw_spec.trim())
        } else {
            (None, trimmed)
        };
        let kind = parse_target_kind(spec)?;
        Ok(Self {
            kind,
            label,
            source: WatchTargetSource::Persisted,
        })
    }

    pub fn parse_with_label(raw: &str, explicit_label: Option<&str>) -> Result<Self, String> {
        let mut target = Self::parse(raw)?;
        if let Some(raw_label) = explicit_label {
            let trimmed = raw_label.trim();
            if !trimmed.is_empty() {
                target.label = Some(validate_label(trimmed)?);
            }
        }
        Ok(target)
    }

    pub fn with_source(mut self, source: WatchTargetSource) -> Self {
        self.source = source;
        self
    }

    pub fn canonical_key(&self) -> String {
        self.kind.canonical_key()
    }

    pub fn display_name(&self) -> String {
        self.label.clone().unwrap_or_else(|| self.canonical_key())
    }
}

fn validate_label(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("watch target label cannot be empty".to_string());
    }
    if trimmed.len() > MAX_LABEL_LEN {
        return Err(format!(
            "watch target label exceeds maximum length of {MAX_LABEL_LEN} characters"
        ));
    }
    if trimmed.chars().any(|ch| ch.is_control() || ch == '=') {
        return Err("watch target label contains invalid control characters or '='".to_string());
    }
    Ok(trimmed.to_string())
}

fn parse_target_kind(spec: &str) -> Result<WatchTargetKind, String> {
    if spec.is_empty() {
        return Err("watch target specification cannot be empty".to_string());
    }
    if spec.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(format!(
            "invalid watch target '{spec}': contains whitespace"
        ));
    }

    // 1. Collateral outpoint: `<64-hex-txid>:<u32>`
    if let Some((txid_hex, vout_str)) = spec.split_once(':') {
        if txid_hex.len() == 64
            && txid_hex.bytes().all(|b| b.is_ascii_hexdigit())
            && !vout_str.is_empty()
            && vout_str.bytes().all(|b| b.is_ascii_digit())
        {
            let hash = hash256_from_hex(txid_hex)
                .map_err(|_| format!("invalid collateral txid in '{spec}'"))?;
            let index = vout_str
                .parse::<u32>()
                .map_err(|_| format!("invalid collateral vout in '{spec}'"))?;
            return Ok(WatchTargetKind::Collateral(OutPoint { hash, index }));
        }
    }

    // 2. Transparent payment address (Mainnet `t1`/`t3`, Testnet/Regtest `tm`/`t2`).
    if address_to_script_pubkey(spec, Network::Mainnet).is_ok()
        || address_to_script_pubkey(spec, Network::Testnet).is_ok()
    {
        return Ok(WatchTargetKind::PaymentAddress(spec.to_string()));
    }

    // 3. FluxNode IP / IP:port (IPv4, IPv6, bracketed IPv6, or `.onion[:port]`).
    if let Some((host, port)) = parse_fluxnode_ip_spec(spec) {
        return Ok(WatchTargetKind::Ip { host, port });
    }

    Err(format!(
        "invalid watch target '{spec}': expected <txid>:<vout>, <ip>[:port], or Flux t-address"
    ))
}

fn parse_fluxnode_ip_spec(raw: &str) -> Option<(String, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Some((sock.ip().to_string(), Some(sock.port())));
    }

    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Some((ip.to_string(), None));
    }

    if let Some(rest) = trimmed.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let ip = inside.parse::<IpAddr>().ok()?;
        if after.is_empty() {
            return Some((ip.to_string(), None));
        }
        let port_str = after.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok()?;
        if port == 0 {
            return None;
        }
        return Some((ip.to_string(), Some(port)));
    }

    // Optional `.onion` or `.onion:port` FluxNode endpoint.
    let (host_part, port_part) = match trimmed.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => {
            let port = p.parse::<u16>().ok()?;
            if port == 0 {
                return None;
            }
            (h, Some(port))
        }
        _ => (trimmed, None),
    };
    let lower = host_part.to_ascii_lowercase();
    if lower.ends_with(".onion") && lower.len() > ".onion".len() {
        let label = &lower[..lower.len() - ".onion".len()];
        if label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Some((lower, port_part));
        }
    }

    None
}

fn normalize_record_ip(record_ip: &str) -> Option<(String, Option<u16>)> {
    parse_fluxnode_ip_spec(record_ip)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedWatchtowerFile {
    version: u32,
    targets: Vec<PersistedWatchTarget>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedWatchTarget {
    spec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

/// Loads persisted watch targets from `<data-dir>/watchtower.json`.
pub fn load_persisted_targets(data_dir: &Path) -> Result<Vec<WatchTarget>, String> {
    let path = data_dir.join(WATCHTOWER_FILE_NAME);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("failed to read {}: {err}", path.display())),
    };
    let parsed: PersistedWatchtowerFile = serde_json::from_str(&raw)
        .map_err(|err| format!("failed to parse {}: {err}", path.display()))?;
    let mut out = Vec::with_capacity(parsed.targets.len());
    let mut seen = HashSet::new();
    for entry in parsed.targets {
        let target = WatchTarget::parse_with_label(&entry.spec, entry.label.as_deref())?
            .with_source(WatchTargetSource::Persisted);
        if seen.insert(target.canonical_key()) {
            out.push(target);
        }
    }
    Ok(out)
}

/// Atomically persists user-managed watch targets to `<data-dir>/watchtower.json` (`0600`).
pub fn save_persisted_targets(data_dir: &Path, targets: &[WatchTarget]) -> Result<(), String> {
    let path = data_dir.join(WATCHTOWER_FILE_NAME);
    let payload = PersistedWatchtowerFile {
        version: WATCHTOWER_FILE_VERSION,
        targets: targets
            .iter()
            .filter(|t| t.source == WatchTargetSource::Persisted)
            .map(|t| PersistedWatchTarget {
                spec: t.canonical_key(),
                label: t.label.clone(),
            })
            .collect(),
    };
    let json = serde_json::to_vec_pretty(&payload)
        .map_err(|err| format!("failed to serialize watchtower targets: {err}"))?;
    write_private_file_atomic(&path, &json)
        .map_err(|err| format!("failed to write {}: {err}", path.display()))
}

// ---------------------------------------------------------------------------
// Deterministic Fleet Evaluation & Payout / Expiry Prediction
// ---------------------------------------------------------------------------

/// Consensus confirmation expiration count matching `ChainState` / C++ `fluxd`.
pub fn fluxnode_confirm_expiration_count(height: i32, consensus: &ConsensusParams) -> u32 {
    let upgrades = &consensus.upgrades;
    let count = if network_upgrade_active(height, upgrades, UpgradeIndex::Pon) {
        FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4
    } else if network_upgrade_active(height, upgrades, UpgradeIndex::Halving) {
        FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3
    } else if network_upgrade_active(height, upgrades, UpgradeIndex::Flux) {
        FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2
    } else {
        FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1
    };
    u32::try_from(count).unwrap_or_default()
}

/// Exact block height at which a `Confirmed` node with `last_confirmed_height` expires if no
/// `UPDATE_CONFIRM` lands, matching `fluxnode_confirm_expire_height` in `crates/chainstate`.
pub fn fluxnode_confirm_expire_height(
    last_confirmed_height: u32,
    consensus: &ConsensusParams,
) -> u32 {
    let mut expiration = fluxnode_confirm_expiration_count(
        i32::try_from(last_confirmed_height).unwrap_or(i32::MAX),
        consensus,
    );
    let mut expire_height = last_confirmed_height
        .saturating_add(expiration)
        .saturating_add(1);
    loop {
        let candidate_height = i32::try_from(expire_height).unwrap_or(i32::MAX);
        let next_expiration = fluxnode_confirm_expiration_count(candidate_height, consensus);
        if next_expiration == expiration {
            break;
        }
        expiration = next_expiration;
        expire_height = last_confirmed_height
            .saturating_add(expiration)
            .saturating_add(1);
    }
    expire_height
}

/// Exact deterministic payout queue comparator matching `FluxnodePayeeKey` in `crates/chainstate`
/// and `viewdeterministicfluxnodelist` in `crates/node/src/rpc.rs`.
pub fn deterministic_payee_sort_key(record: &FluxnodeRecord) -> (u32, bool, [u8; 32], u32) {
    let has_last_paid = record.last_paid_height > 0;
    let comparator_height = if has_last_paid {
        record.last_paid_height
    } else {
        record.confirmed_height
    };
    (
        comparator_height,
        has_last_paid,
        record.collateral.hash,
        record.collateral.index,
    )
}

/// Estimates seconds to payout for `est_blocks` blocks ahead of `tip_height`, respecting
/// pre-PoN (`pow_target_spacing`) and post-PoN (`pon_target_spacing`) block spacing and
/// upgrade boundary crossings.
pub fn estimate_seconds_for_blocks(
    tip_height: i32,
    est_blocks: u64,
    consensus: &ConsensusParams,
) -> u64 {
    let pow_spacing = u64::try_from(consensus.pow_target_spacing.max(1)).unwrap_or(120);
    let pon_spacing = u64::try_from(consensus.pon_target_spacing.max(1)).unwrap_or(30);
    if network_upgrade_active(tip_height, &consensus.upgrades, UpgradeIndex::Pon) {
        return est_blocks.saturating_mul(pon_spacing);
    }
    let pon_activation = consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
    if pon_activation > tip_height {
        let blocks_until_pon = u64::try_from(pon_activation - tip_height).unwrap_or(u64::MAX);
        if est_blocks > blocks_until_pon {
            let pre_blocks = blocks_until_pon;
            let post_blocks = est_blocks - pre_blocks;
            return pre_blocks
                .saturating_mul(pow_spacing)
                .saturating_add(post_blocks.saturating_mul(pon_spacing));
        }
    }
    est_blocks.saturating_mul(pow_spacing)
}

/// Evaluated live status of one watched FluxNode.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WatchedNodeSnapshot {
    pub state_key: String,
    pub target: String,
    pub label: Option<String>,
    pub collateral: Option<String>,
    pub ip: Option<String>,
    pub payment_address: Option<String>,
    pub tier: WatchTier,
    pub status: WatchNodeStatus,
    pub rank: Option<usize>,
    pub tier_total: Option<usize>,
    pub est_blocks_to_payout: Option<u64>,
    pub est_seconds_to_payout: Option<u64>,
    pub est_payout_zatoshi: Option<i64>,
    pub blocks_until_confirm_expiry: Option<u32>,
    pub dos_eligible_in: Option<u32>,
    pub start_height: Option<u32>,
    pub confirmed_height: Option<u32>,
    pub last_confirmed_height: Option<u32>,
    pub last_paid_height: Option<u32>,
    pub observed_payouts: u64,
    pub observed_pon_mints: u64,
    pub last_pon_mint_height: Option<i32>,
}

impl WatchedNodeSnapshot {
    pub fn display_name(&self) -> String {
        if let Some(label) = self.label.as_deref() {
            return label.to_string();
        }
        if let Some(collateral) = self.collateral.as_deref() {
            return collateral.to_string();
        }
        self.target.clone()
    }
}

/// Summary counts for a fleet snapshot.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FleetSummary {
    pub total_nodes: usize,
    pub confirmed: usize,
    pub started: usize,
    pub dos: usize,
    pub missing: usize,
}

/// Pure deterministic evaluation of watched targets against local `ChainState`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetSnapshot {
    pub tip_height: i32,
    pub tip_time: u32,
    pub pon_active: bool,
    pub block_spacing_seconds: u64,
    pub tier_totals: [usize; 3],
    pub summary: FleetSummary,
    pub nodes: Vec<WatchedNodeSnapshot>,
}

fn derive_payment_address<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    record: &FluxnodeRecord,
    chain_params: &ChainParams,
) -> Option<String> {
    let network = chain_params.network;
    if let Some(key) = record.p2sh_script {
        let script = chainstate.fluxnode_key_bytes(key).ok()??;
        let inner = hash160(script.as_ref());
        let mut pubkey = Vec::with_capacity(23);
        pubkey.extend_from_slice(&[0xa9, 0x14]);
        pubkey.extend_from_slice(&inner);
        pubkey.push(0x87);
        return script_pubkey_to_address(&pubkey, network);
    }
    if let Some(key) = record.collateral_pubkey {
        let pubkey = chainstate.fluxnode_key_bytes(key).ok()??;
        let is_p2sh_signing_key = chain_params
            .fluxnode
            .p2sh_public_keys
            .iter()
            .filter_map(|entry| decode_hex_bytes(entry.key))
            .any(|expected| expected.as_slice() == pubkey.as_ref());
        if is_p2sh_signing_key {
            let utxo = chainstate.utxo_entry(&record.collateral).ok()??;
            return script_pubkey_to_address(&utxo.script_pubkey, network);
        }
        let hash = hash160(pubkey.as_ref());
        let mut script = Vec::with_capacity(25);
        script.extend_from_slice(&[0x76, 0xa9, 0x14]);
        script.extend_from_slice(&hash);
        script.extend_from_slice(&[0x88, 0xac]);
        return script_pubkey_to_address(&script, network);
    }
    None
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let trimmed = hex.trim();
    if !trimmed.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    let (chunks, remainder) = trimmed.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    for pair in chunks {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Evaluates all `targets` deterministically against the local `ChainState` FluxNode database.
pub fn evaluate_fleet_snapshot<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    chain_params: &ChainParams,
    targets: &[WatchTarget],
) -> Result<FleetSnapshot, String> {
    let (tip_height, tip_time) = match chainstate.best_block().map_err(|e| e.to_string())? {
        Some(tip) => {
            let tip_time = chainstate
                .header_entry(&tip.hash)
                .map_err(|e| e.to_string())?
                .map(|entry| entry.time)
                .unwrap_or(0);
            (tip.height, tip_time)
        }
        None => (0, 0),
    };
    let tip_height_u32 = u32::try_from(tip_height.max(0)).unwrap_or(0);
    let pon_active = network_upgrade_active(
        tip_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Pon,
    );
    let block_spacing_seconds = if pon_active {
        u64::try_from(chain_params.consensus.pon_target_spacing.max(1)).unwrap_or(30)
    } else {
        u64::try_from(chain_params.consensus.pow_target_spacing.max(1)).unwrap_or(120)
    };

    if targets.is_empty() {
        return Ok(FleetSnapshot {
            tip_height,
            tip_time,
            pon_active,
            block_spacing_seconds,
            tier_totals: [0, 0, 0],
            summary: FleetSummary::default(),
            nodes: Vec::new(),
        });
    }

    let records = chainstate.fluxnode_records().map_err(|e| e.to_string())?;

    // Build deterministic per-tier payout queues matching ChainState / viewdeterministicfluxnodelist.
    let mut tier_queues: [Vec<&FluxnodeRecord>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut by_outpoint: HashMap<&OutPoint, &FluxnodeRecord> =
        HashMap::with_capacity(records.len());
    for record in &records {
        by_outpoint.insert(&record.collateral, record);
        if record.status == FluxnodeStatus::Confirmed && (1..=3).contains(&record.tier) {
            tier_queues[(record.tier - 1) as usize].push(record);
        }
    }

    let mut rank_by_outpoint: HashMap<&OutPoint, (usize, usize)> = HashMap::new();
    let mut tier_totals = [0usize; 3];
    for (idx, queue) in tier_queues.iter_mut().enumerate() {
        queue.sort_by_key(|record| deterministic_payee_sort_key(record));
        let total = queue.len();
        tier_totals[idx] = total;
        for (pos, record) in queue.iter().enumerate() {
            rank_by_outpoint.insert(&record.collateral, (pos + 1, total));
        }
    }

    // Only derive payment addresses across the full set if at least one PaymentAddress target exists.
    let has_address_target = targets
        .iter()
        .any(|t| matches!(t.kind, WatchTargetKind::PaymentAddress(_)));
    let mut by_payment_address: HashMap<String, Vec<&FluxnodeRecord>> = HashMap::new();
    if has_address_target {
        for record in &records {
            if let Some(addr) = derive_payment_address(chainstate, record, chain_params) {
                by_payment_address.entry(addr).or_default().push(record);
            }
        }
    }

    let start_exp_u32 = u32::try_from(if pon_active {
        FLUXNODE_START_TX_EXPIRATION_HEIGHT_V2
    } else {
        FLUXNODE_START_TX_EXPIRATION_HEIGHT
    })
    .unwrap_or(60);
    let dos_remove_u32 = u32::try_from(if pon_active {
        FLUXNODE_DOS_REMOVE_AMOUNT_V2
    } else {
        FLUXNODE_DOS_REMOVE_AMOUNT
    })
    .unwrap_or(180);

    let mut seen_collaterals: HashSet<OutPoint> = HashSet::new();
    let mut nodes: Vec<WatchedNodeSnapshot> = Vec::new();

    for target in targets {
        let mut matched: Vec<&FluxnodeRecord> = match &target.kind {
            WatchTargetKind::Collateral(outpoint) => {
                by_outpoint.get(outpoint).copied().into_iter().collect()
            }
            WatchTargetKind::Ip { host, port } => records
                .iter()
                .filter(|record| {
                    normalize_record_ip(&record.ip).is_some_and(|(rec_host, rec_port)| {
                        rec_host.eq_ignore_ascii_case(host)
                            && match port {
                                Some(wanted) => rec_port == Some(*wanted),
                                None => true,
                            }
                    })
                })
                .collect(),
            WatchTargetKind::PaymentAddress(addr) => {
                by_payment_address.get(addr).cloned().unwrap_or_default()
            }
        };

        // Deterministic ordering when an IP or payment address matches multiple nodes.
        matched.sort_by(|a, b| {
            a.collateral
                .hash
                .cmp(&b.collateral.hash)
                .then_with(|| a.collateral.index.cmp(&b.collateral.index))
        });

        if matched.is_empty() {
            let (collateral, ip, payment_address) = match &target.kind {
                WatchTargetKind::Collateral(outpoint) => (
                    Some(format!(
                        "{}:{}",
                        hash256_to_hex(&outpoint.hash),
                        outpoint.index
                    )),
                    None,
                    None,
                ),
                WatchTargetKind::Ip { .. } => (None, Some(target.canonical_key()), None),
                WatchTargetKind::PaymentAddress(addr) => (None, None, Some(addr.clone())),
            };
            nodes.push(WatchedNodeSnapshot {
                state_key: target.canonical_key(),
                target: target.canonical_key(),
                label: target.label.clone(),
                collateral,
                ip,
                payment_address,
                tier: WatchTier::Unknown,
                status: WatchNodeStatus::Missing,
                rank: None,
                tier_total: None,
                est_blocks_to_payout: None,
                est_seconds_to_payout: None,
                est_payout_zatoshi: None,
                blocks_until_confirm_expiry: None,
                dos_eligible_in: None,
                start_height: None,
                confirmed_height: None,
                last_confirmed_height: None,
                last_paid_height: None,
                observed_payouts: 0,
                observed_pon_mints: 0,
                last_pon_mint_height: None,
            });
            continue;
        }

        let multi_match = matched.len() > 1;
        for (match_idx, record) in matched.into_iter().enumerate() {
            if !seen_collaterals.insert(record.collateral.clone()) {
                continue;
            }
            let collateral_str = format!(
                "{}:{}",
                hash256_to_hex(&record.collateral.hash),
                record.collateral.index
            );
            let tier = WatchTier::from_tier_id(record.tier);
            let status = match record.status {
                FluxnodeStatus::Confirmed => WatchNodeStatus::Confirmed,
                FluxnodeStatus::Started => WatchNodeStatus::Started,
                FluxnodeStatus::DosProtection => WatchNodeStatus::Dos,
            };

            let (rank, tier_total, est_blocks_to_payout, est_seconds_to_payout, est_payout_zatoshi) =
                if status == WatchNodeStatus::Confirmed {
                    if let Some(&(rank, total)) = rank_by_outpoint.get(&record.collateral) {
                        let start_payments_offset = if (tip_height as i64) + 1
                            < chain_params.fluxnode.start_payments_height
                        {
                            u64::try_from(
                                chain_params.fluxnode.start_payments_height
                                    - (tip_height as i64)
                                    - 1,
                            )
                            .unwrap_or(0)
                        } else {
                            0
                        };
                        let est_blocks = start_payments_offset.saturating_add(rank as u64);
                        let est_secs = estimate_seconds_for_blocks(
                            tip_height,
                            est_blocks,
                            &chain_params.consensus,
                        );
                        let payout_height = tip_height
                            .saturating_add(i32::try_from(est_blocks).unwrap_or(i32::MAX));
                        let subsidy = block_subsidy(payout_height, &chain_params.consensus);
                        let payout_zat = tier.tier_id().map(|id| {
                            fluxnode_subsidy(
                                payout_height,
                                subsidy,
                                id as i32,
                                &chain_params.consensus,
                            )
                        });
                        (
                            Some(rank),
                            Some(total),
                            Some(est_blocks),
                            Some(est_secs),
                            payout_zat,
                        )
                    } else {
                        (None, None, None, None, None)
                    }
                } else {
                    let known_tier_total = tier.tier_id().map(|id| tier_totals[(id - 1) as usize]);
                    (None, known_tier_total, None, None, None)
                };

            let (blocks_until_confirm_expiry, dos_eligible_in) = match record.status {
                FluxnodeStatus::Confirmed => {
                    let expire_height = fluxnode_confirm_expire_height(
                        record.last_confirmed_height,
                        &chain_params.consensus,
                    );
                    (Some(expire_height.saturating_sub(tip_height_u32)), None)
                }
                FluxnodeStatus::Started => {
                    let expire_height = record.start_height.saturating_add(start_exp_u32);
                    (Some(expire_height.saturating_sub(tip_height_u32)), None)
                }
                FluxnodeStatus::DosProtection => {
                    let eligible_height = record.start_height.saturating_add(dos_remove_u32);
                    (None, Some(eligible_height.saturating_sub(tip_height_u32)))
                }
            };

            let payment_address = derive_payment_address(chainstate, record, chain_params);
            let label = match (&target.label, multi_match) {
                (Some(lbl), true) => Some(format!("{lbl}#{}", match_idx + 1)),
                (Some(lbl), false) => Some(lbl.clone()),
                (None, _) => None,
            };

            nodes.push(WatchedNodeSnapshot {
                state_key: collateral_str.clone(),
                target: target.canonical_key(),
                label,
                collateral: Some(collateral_str),
                ip: (!record.ip.is_empty()).then(|| record.ip.clone()),
                payment_address,
                tier,
                status,
                rank,
                tier_total,
                est_blocks_to_payout,
                est_seconds_to_payout,
                est_payout_zatoshi,
                blocks_until_confirm_expiry,
                dos_eligible_in,
                start_height: Some(record.start_height),
                confirmed_height: (record.confirmed_height > 0).then_some(record.confirmed_height),
                last_confirmed_height: (record.last_confirmed_height > 0)
                    .then_some(record.last_confirmed_height),
                last_paid_height: (record.last_paid_height > 0).then_some(record.last_paid_height),
                observed_payouts: 0,
                observed_pon_mints: 0,
                last_pon_mint_height: None,
            });
        }
    }

    let mut summary = FleetSummary {
        total_nodes: nodes.len(),
        ..Default::default()
    };
    for node in &nodes {
        match node.status {
            WatchNodeStatus::Confirmed => summary.confirmed += 1,
            WatchNodeStatus::Started => summary.started += 1,
            WatchNodeStatus::Dos => summary.dos += 1,
            WatchNodeStatus::Missing => summary.missing += 1,
        }
    }

    Ok(FleetSnapshot {
        tip_height,
        tip_time,
        pon_active,
        block_spacing_seconds,
        tier_totals,
        summary,
        nodes,
    })
}

// ---------------------------------------------------------------------------
// Alerts & Fail-Closed Webhook Delivery
// ---------------------------------------------------------------------------

/// Event kinds emitted by `WatchtowerEngine`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchAlertKind {
    EnteredDos,
    RemovedFromList,
    ConfirmExpiringSoon,
    PayoutReceived,
    PonBlockMinted,
    RecoveredToConfirmed,
}

impl WatchAlertKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EnteredDos => "entered_dos",
            Self::RemovedFromList => "removed_from_list",
            Self::ConfirmExpiringSoon => "confirm_expiring_soon",
            Self::PayoutReceived => "payout_received",
            Self::PonBlockMinted => "pon_block_minted",
            Self::RecoveredToConfirmed => "recovered_to_confirmed",
        }
    }

    pub fn severity(self) -> AlertSeverity {
        match self {
            Self::EnteredDos | Self::RemovedFromList => AlertSeverity::Critical,
            Self::ConfirmExpiringSoon => AlertSeverity::Warning,
            Self::PayoutReceived | Self::PonBlockMinted | Self::RecoveredToConfirmed => {
                AlertSeverity::Info
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertSeverity {
    Info,
    Warning,
    Critical,
}

impl AlertSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warning => "WARN",
            Self::Critical => "CRITICAL",
        }
    }
}

/// Recorded watchtower alert event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WatchtowerAlert {
    pub id: u64,
    pub timestamp: u64,
    pub height: i32,
    pub kind: WatchAlertKind,
    pub severity: AlertSeverity,
    pub node_key: String,
    pub label: Option<String>,
    pub tier: WatchTier,
    pub message: String,
    pub webhook_dispatched: bool,
}

/// Webhook payload formatting mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookFormat {
    #[default]
    Auto,
    Discord,
    Slack,
    Generic,
}

impl WebhookFormat {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "discord" => Ok(Self::Discord),
            "slack" => Ok(Self::Slack),
            "generic" | "json" | "ntfy" => Ok(Self::Generic),
            other => Err(format!(
                "invalid watch webhook format '{other}' (expected auto|discord|slack|generic)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Generic => "generic",
        }
    }

    pub fn resolve(self, url: &str) -> ResolvedWebhookFormat {
        match self {
            Self::Discord => ResolvedWebhookFormat::Discord,
            Self::Slack => ResolvedWebhookFormat::Slack,
            Self::Generic => ResolvedWebhookFormat::Generic,
            Self::Auto => detect_webhook_format(url),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolvedWebhookFormat {
    Discord,
    Slack,
    Generic,
}

impl ResolvedWebhookFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Generic => "generic",
        }
    }
}

/// Webhook configuration for asynchronous watchtower notifications.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebhookConfig {
    pub url: String,
    pub format: WebhookFormat,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedWebhookUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub is_loopback: bool,
    pub is_literal_loopback_ip: bool,
    pub literal_addr: Option<std::net::SocketAddr>,
    pub is_bracketed_ipv6: bool,
}

/// Parses and validates webhook URL syntax + HTTPS requirement (ignoring Tor/proxy state).
///
/// Enforces HTTPS for all non-loopback endpoints; allows `http://` only for loopback hosts
/// (`127.0.0.1`, `127.x.x.x`, `[::1]`, `localhost`) so local tests and relays work cleanly.
pub fn validate_webhook_url_syntax(raw_url: &str) -> Result<ValidatedWebhookUrl, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("watchtower webhook URL cannot be empty".to_string());
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("watchtower webhook URL contains whitespace or control characters".to_string());
    }
    if trimmed.contains('#') {
        return Err(
            "watchtower webhook URL must not contain '#' fragments (prevents URL parser host differentials)"
                .to_string(),
        );
    }

    let (scheme_raw, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| "watchtower webhook URL must start with https:// or http://".to_string())?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return Err(format!(
            "unsupported watchtower webhook scheme '{scheme}' (only https:// and loopback http:// are allowed)"
        ));
    }

    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return Err("invalid watchtower webhook URL authority".to_string());
    }

    let (host, port, literal_ip, is_bracketed_ipv6) =
        extract_authority_parts(authority, &scheme)
            .ok_or_else(|| "invalid watchtower webhook URL host or port".to_string())?;
    let is_literal_loopback = is_literal_loopback_ip(&host);
    let is_loopback = is_loopback_host(&host);

    if scheme == "http" && !is_loopback {
        return Err(
            "watchtower webhook URL must use https:// for non-loopback hosts (http:// is permitted only for loopback 127.0.0.1 / [::1] / localhost)"
                .to_string(),
        );
    }
    if scheme == "https" && is_bracketed_ipv6 {
        return Err(
            "watchtower webhook https:// with bracketed IPv6 literal hosts is not supported (prevents HTTP client IPv6 parser DNS leak; use http://[::1]:<port>/... for local IPv6 loopback or https:// with a hostname/IPv4)"
                .to_string(),
        );
    }

    Ok(ValidatedWebhookUrl {
        scheme,
        host,
        port,
        path: path.to_string(),
        is_loopback,
        is_literal_loopback_ip: is_literal_loopback,
        literal_addr: literal_ip.map(|ip| std::net::SocketAddr::new(ip, port)),
        is_bracketed_ipv6,
    })
}

/// Validates webhook URL syntax, HTTPS requirement, and fail-closed Tor/proxy privacy invariant.
///
/// Under `--tor`/`--proxy` privacy mode, ONLY literal loopback IP addresses (`127.0.0.1` / `127.x`
/// or `[::1]` verified via `IpAddr::is_loopback()`) are accepted; hostnames including `localhost`
/// are rejected so OS DNS resolution or `/etc/hosts` overrides can never leak clearnet traffic.
pub fn validate_webhook_url_with_proxy_flag(
    raw_url: &str,
    proxy_active: bool,
) -> Result<ValidatedWebhookUrl, String> {
    let parsed = validate_webhook_url_syntax(raw_url)?;
    if proxy_active && !parsed.is_literal_loopback_ip {
        return Err(
            "watchtower webhook delivery requires a literal loopback IP (127.0.0.1 or [::1]) while --tor/--proxy privacy mode is active; hostnames (including localhost) and non-loopback URLs are disabled to prevent OS DNS resolution and clearnet IP leaks"
                .to_string(),
        );
    }
    Ok(parsed)
}

/// Validates webhook URL against current process `configured_p2p_proxy()` privacy state.
pub fn validate_webhook_url(raw_url: &str) -> Result<ValidatedWebhookUrl, String> {
    validate_webhook_url_with_proxy_flag(raw_url, crate::configured_p2p_proxy().is_some())
}

fn extract_authority_parts(
    authority: &str,
    scheme: &str,
) -> Option<(String, u16, Option<IpAddr>, bool)> {
    let default_port = if scheme == "https" { 443u16 } else { 80u16 };
    if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host = &stripped[..end];
        let rest = &stripped[end + 1..];
        if host.is_empty() {
            return None;
        }
        // Validate IPv6 syntax strictly inside brackets.
        let ip: IpAddr = host.parse().ok()?;
        let port = if !rest.is_empty() {
            let port_str = rest.strip_prefix(':')?;
            let port: u16 = port_str.parse().ok()?;
            if port == 0 {
                return None;
            }
            port
        } else {
            default_port
        };
        return Some((ip.to_string(), port, Some(ip), true));
    }

    let (host, port) = match authority.split_once(':') {
        Some((h, port_str)) => {
            if h.is_empty() || h.contains(':') {
                return None;
            }
            let port: u16 = port_str.parse().ok()?;
            if port == 0 {
                return None;
            }
            (h, port)
        }
        None => (authority, default_port),
    };

    if host.is_empty() || host.contains('[') || host.contains(']') {
        return None;
    }
    let lower = host.to_ascii_lowercase();
    let literal_ip = lower.parse::<IpAddr>().ok();
    Some((lower, port, literal_ip, false))
}

fn is_literal_loopback_ip(host: &str) -> bool {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    unbracketed
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn is_loopback_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    match unbracketed.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(IpAddr::V6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

fn detect_webhook_format(url: &str) -> ResolvedWebhookFormat {
    let Ok(parsed) = validate_webhook_url_syntax(url) else {
        return ResolvedWebhookFormat::Generic;
    };
    let host = parsed.host.to_ascii_lowercase();
    let path_lower = parsed.path.to_ascii_lowercase();
    let is_discord_host = host == "discord.com"
        || host.ends_with(".discord.com")
        || host == "discordapp.com"
        || host.ends_with(".discordapp.com");
    if is_discord_host
        && (path_lower.starts_with("/api/webhooks/") || path_lower.contains("/webhooks/"))
    {
        return ResolvedWebhookFormat::Discord;
    }
    if host == "hooks.slack.com" || host == "hooks.gov-slack.com" {
        return ResolvedWebhookFormat::Slack;
    }
    ResolvedWebhookFormat::Generic
}

/// Redacts sensitive webhook path/token components for safe RPC/TUI/log display.
pub fn redact_webhook_url(raw_url: &str) -> String {
    match validate_webhook_url_syntax(raw_url) {
        Ok(parsed) => {
            let host = if parsed.host.contains(':') {
                format!("[{}]", parsed.host)
            } else {
                parsed.host
            };
            format!("{}://{}/<redacted>", parsed.scheme, host)
        }
        Err(_) => "<invalid-webhook-url>".to_string(),
    }
}

/// Formats a `WatchtowerAlert` into a Discord, Slack, or structured generic JSON payload.
pub fn format_webhook_payload(format: WebhookFormat, url: &str, alert: &WatchtowerAlert) -> Value {
    let resolved = format.resolve(url);
    let node_label = alert
        .label
        .as_deref()
        .map(sanitize_terminal_text)
        .unwrap_or_else(|| sanitize_terminal_text(&alert.node_key));
    let clean_msg = sanitize_terminal_text(&alert.message);
    let summary_line = format!(
        "[FluxNode Watchtower][{}] {} ({}): {} (height {})",
        alert.severity.badge(),
        node_label,
        alert.tier.as_str(),
        clean_msg,
        alert.height
    );
    match resolved {
        ResolvedWebhookFormat::Discord => json!({
            "content": summary_line,
        }),
        ResolvedWebhookFormat::Slack => json!({
            "text": summary_line,
        }),
        ResolvedWebhookFormat::Generic => json!({
            "source": "fluxd-watchtower",
            "id": alert.id,
            "event": alert.kind.as_str(),
            "severity": alert.severity.as_str(),
            "height": alert.height,
            "timestamp": alert.timestamp,
            "node": alert.node_key,
            "label": alert.label,
            "tier": alert.tier.as_str(),
            "message": clean_msg,
        }),
    }
}

/// Delivers an `http://` POST directly to a pre-parsed `SocketAddr` over TCP so OS DNS
/// resolution is never invoked (avoiding the `minreq 3.0.0` `[::1]` URL parser differential).
fn send_http_post_direct(
    addr: std::net::SocketAddr,
    validated: &ValidatedWebhookUrl,
    body: &[u8],
    redacted_url: &str,
) -> Result<u16, String> {
    use std::io::Write;
    let timeout = Duration::from_secs(WEBHOOK_TIMEOUT_SECS);
    let mut stream = std::net::TcpStream::connect_timeout(&addr, timeout)
        .map_err(|err| format!("webhook POST to {redacted_url} failed: {err}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);

    let host_header = if addr.ip().is_ipv6() {
        format!("[{}]:{}", addr.ip(), addr.port())
    } else {
        format!("{}:{}", addr.ip(), addr.port())
    };
    let target = if validated.path.is_empty() {
        "/".to_string()
    } else if validated.path.starts_with('/') {
        validated.path.clone()
    } else {
        format!("/{}", validated.path)
    };
    let request_head = format!(
        "POST {target} HTTP/1.1\r\nHost: {host_header}\r\nContent-Type: application/json\r\nUser-Agent: fluxd-rust-watchtower/0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(request_head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .and_then(|()| stream.flush())
        .map_err(|err| format!("webhook POST to {redacted_url} failed: {err}"))?;

    // Read status line + bounded response bytes.
    let mut resp_buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let max_read = MAX_WEBHOOK_STATUS_LINE_BYTES
        .saturating_add(MAX_WEBHOOK_RESPONSE_HEADERS_BYTES)
        .saturating_add(MAX_WEBHOOK_RESPONSE_BYTES);
    let mut total_read = 0usize;
    let mut status_line_end: Option<usize> = None;
    while total_read < max_read {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                total_read = total_read.saturating_add(n);
                if status_line_end.is_none() {
                    let take = n.min(MAX_WEBHOOK_STATUS_LINE_BYTES.saturating_sub(resp_buf.len()));
                    resp_buf.extend_from_slice(&chunk[..take]);
                    if let Some(pos) = resp_buf.windows(2).position(|w| w == b"\r\n") {
                        status_line_end = Some(pos);
                    } else if resp_buf.len() >= MAX_WEBHOOK_STATUS_LINE_BYTES {
                        return Err(format!(
                            "webhook POST to {redacted_url} failed: HTTP status line exceeded limit"
                        ));
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                if status_line_end.is_some() {
                    break;
                }
                return Err(format!("webhook POST to {redacted_url} failed: {err}"));
            }
        }
    }

    let line_end = status_line_end.ok_or_else(|| {
        format!("webhook POST to {redacted_url} failed: missing HTTP status line")
    })?;
    let status_line = std::str::from_utf8(&resp_buf[..line_end]).map_err(|_| {
        format!("webhook POST to {redacted_url} failed: invalid UTF-8 HTTP status line")
    })?;
    let mut parts = status_line.split_whitespace();
    let http_ver = parts.next().unwrap_or("");
    let status_code_str = parts.next().unwrap_or("");
    if !http_ver.starts_with("HTTP/1.") {
        return Err(format!(
            "webhook POST to {redacted_url} failed: invalid HTTP status line"
        ));
    }
    let status: u16 = status_code_str
        .parse()
        .map_err(|_| format!("webhook POST to {redacted_url} failed: invalid HTTP status code"))?;
    if (200..=299).contains(&status) {
        Ok(status)
    } else {
        Err(format!(
            "webhook endpoint {redacted_url} returned HTTP status {status}"
        ))
    }
}

/// Sends a single watchtower alert over HTTP/HTTPS with strict fail-closed Tor/proxy enforcement
/// and a bounded 5s timeout (redirects disabled).
pub fn send_webhook_alert_with_proxy_flag(
    config: &WebhookConfig,
    alert: &WatchtowerAlert,
    proxy_active: bool,
) -> Result<u16, String> {
    // Hard privacy invariant: validate scheme + fail closed under Tor/proxy before touching sockets/DNS.
    let validated = validate_webhook_url_with_proxy_flag(&config.url, proxy_active)?;
    let payload = format_webhook_payload(config.format, &config.url, alert);
    let body = serde_json::to_vec(&payload)
        .map_err(|err| format!("failed to serialize webhook payload: {err}"))?;
    let redacted = redact_webhook_url(&config.url);

    // Direct SocketAddr HTTP delivery for literal IP targets (127.0.0.1 and [::1]) guarantees
    // zero OS DNS calls and avoids the `minreq 3.0.0` bracketed-IPv6 parser bug.
    if validated.scheme == "http" {
        if let Some(addr) = validated.literal_addr {
            return send_http_post_direct(addr, &validated, &body, &redacted);
        }
    }
    if validated.is_bracketed_ipv6 {
        return Err(format!(
            "refusing to pass bracketed IPv6 webhook URL {redacted} to HTTP client"
        ));
    }

    let mut resp = minreq::post(&config.url)
        .with_header("Content-Type", "application/json")
        .with_header("User-Agent", "fluxd-rust-watchtower/0.1")
        .with_body(body)
        .with_timeout(WEBHOOK_TIMEOUT_SECS)
        .with_follow_redirects(false)
        .with_max_redirects(0)
        .with_max_headers_size(Some(MAX_WEBHOOK_RESPONSE_HEADERS_BYTES))
        .with_max_status_line_length(Some(MAX_WEBHOOK_STATUS_LINE_BYTES))
        .send_lazy()
        .map_err(|err| format!("webhook POST to {redacted} failed: {err}"))?;

    let status = resp.status_code;
    // Drain response body up to a small cap so connections close cleanly.
    let mut drain = [0u8; 1024];
    let mut drained = 0usize;
    while drained < MAX_WEBHOOK_RESPONSE_BYTES {
        match resp.read(&mut drain) {
            Ok(0) => break,
            Ok(n) => drained = drained.saturating_add(n),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }

    if (200..=299).contains(&status) {
        Ok(status)
    } else {
        Err(format!(
            "webhook endpoint {redacted} returned HTTP status {status}"
        ))
    }
}

/// Sends a single watchtower alert checking `crate::configured_p2p_proxy().is_some()`.
pub fn send_webhook_alert(config: &WebhookConfig, alert: &WatchtowerAlert) -> Result<u16, String> {
    send_webhook_alert_with_proxy_flag(config, alert, crate::configured_p2p_proxy().is_some())
}

// ---------------------------------------------------------------------------
// WatchtowerEngine (State Tracking, Cooldowns, Persistence, Async Dispatcher)
// ---------------------------------------------------------------------------

/// Configuration for `WatchtowerEngine`.
#[derive(Clone, Debug)]
pub struct WatchtowerConfig {
    pub initial_targets: Vec<WatchTarget>,
    pub webhook: Option<WebhookConfig>,
    pub confirm_warn_blocks: u32,
    pub alert_cooldown_secs: u64,
}

impl Default for WatchtowerConfig {
    fn default() -> Self {
        Self {
            initial_targets: Vec::new(),
            webhook: None,
            confirm_warn_blocks: DEFAULT_CONFIRM_WARN_BLOCKS,
            alert_cooldown_secs: DEFAULT_ALERT_COOLDOWN_SECS,
        }
    }
}

/// Live webhook status and delivery counters exposed via RPC and TUI.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct WebhookStatusSnapshot {
    pub configured: bool,
    pub enabled: bool,
    pub format: Option<String>,
    pub endpoint: Option<String>,
    pub blocked_by_proxy: bool,
    pub blocked_reason: Option<String>,
    pub sent_count: u64,
    pub failed_count: u64,
    pub dropped_count: u64,
    pub blocked_count: u64,
    pub last_error: Option<String>,
    pub last_sent_at: Option<u64>,
}

/// Complete watchtower status snapshot for RPC and TUI rendering.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WatchtowerSnapshot {
    pub tip_height: i32,
    pub tip_time: u32,
    pub pon_active: bool,
    pub block_spacing_seconds: u64,
    pub confirm_warn_blocks: u32,
    pub watched_targets: usize,
    pub summary: FleetSummary,
    pub nodes: Vec<WatchedNodeSnapshot>,
    pub alerts: Vec<WatchtowerAlert>,
    pub webhook: WebhookStatusSnapshot,
}

impl Default for WatchtowerSnapshot {
    fn default() -> Self {
        Self {
            tip_height: 0,
            tip_time: 0,
            pon_active: false,
            block_spacing_seconds: 120,
            confirm_warn_blocks: DEFAULT_CONFIRM_WARN_BLOCKS,
            watched_targets: 0,
            summary: FleetSummary::default(),
            nodes: Vec::new(),
            alerts: Vec::new(),
            webhook: WebhookStatusSnapshot::default(),
        }
    }
}

#[derive(Clone, Debug)]
struct TrackedNodeState {
    status: WatchNodeStatus,
    tier: WatchTier,
    label: Option<String>,
    last_paid_height: u32,
    observed_payouts: u64,
    observed_pon_mints: u64,
    last_pon_mint_height: Option<i32>,
}

#[derive(Default)]
struct WebhookRuntimeStats {
    sent_count: u64,
    failed_count: u64,
    dropped_count: u64,
    blocked_count: u64,
    last_error: Option<String>,
    last_sent_at: Option<u64>,
}

struct WatchtowerInner {
    data_dir: PathBuf,
    targets: Vec<WatchTarget>,
    confirm_warn_blocks: u32,
    alert_cooldown_secs: u64,
    webhook: Option<WebhookConfig>,
    webhook_tx: Option<Sender<WatchtowerAlert>>,
    next_alert_id: u64,
    initialized: bool,
    last_scanned_pon_height: Option<i32>,
    node_states: HashMap<String, TrackedNodeState>,
    alert_cooldowns: HashMap<(String, WatchAlertKind), u64>,
    height_dedupe: HashSet<(String, WatchAlertKind, i32)>,
    recent_alerts: VecDeque<WatchtowerAlert>,
    last_snapshot: WatchtowerSnapshot,
}

/// Thread-safe watchtower engine maintaining watched targets, transition state,
/// bounded alert ring buffer, and non-blocking webhook dispatch.
pub struct WatchtowerEngine {
    inner: Mutex<WatchtowerInner>,
    webhook_stats: Arc<Mutex<WebhookRuntimeStats>>,
}

impl WatchtowerEngine {
    /// Creates a new engine by loading `<data-dir>/watchtower.json` and merging CLI/conf targets.
    pub fn load_or_new(data_dir: PathBuf, config: WatchtowerConfig) -> Self {
        let persisted = match load_persisted_targets(&data_dir) {
            Ok(targets) => targets,
            Err(err) => {
                log_warn!("Watchtower: {err}; starting with CLI/conf targets only");
                Vec::new()
            }
        };

        let mut merged: Vec<WatchTarget> = Vec::new();
        let mut by_key: HashMap<String, usize> = HashMap::new();

        for target in config.initial_targets {
            let t = target.with_source(WatchTargetSource::Config);
            let key = t.canonical_key();
            if let Some(&idx) = by_key.get(&key) {
                if t.label.is_some() {
                    merged[idx].label = t.label;
                }
            } else {
                by_key.insert(key, merged.len());
                merged.push(t);
            }
        }
        for target in persisted {
            let key = target.canonical_key();
            if let Some(&idx) = by_key.get(&key) {
                if target.label.is_some() {
                    merged[idx].label = target.label;
                }
            } else {
                by_key.insert(key, merged.len());
                merged.push(target);
            }
        }

        let webhook_stats = Arc::new(Mutex::new(WebhookRuntimeStats::default()));
        let webhook_tx = config
            .webhook
            .as_ref()
            .map(|cfg| spawn_webhook_worker(cfg.clone(), Arc::clone(&webhook_stats)));

        if let Some(cfg) = config.webhook.as_ref() {
            if let Err(reason) = validate_webhook_url(&cfg.url) {
                log_warn!(
                    "Watchtower webhook {} disabled: {reason}",
                    redact_webhook_url(&cfg.url)
                );
            }
        }

        let mut initial_snapshot = WatchtowerSnapshot {
            confirm_warn_blocks: config.confirm_warn_blocks,
            watched_targets: merged.len(),
            ..Default::default()
        };
        initial_snapshot.webhook =
            build_webhook_status_snapshot(config.webhook.as_ref(), &webhook_stats);

        Self {
            inner: Mutex::new(WatchtowerInner {
                data_dir,
                targets: merged,
                confirm_warn_blocks: config.confirm_warn_blocks,
                alert_cooldown_secs: config.alert_cooldown_secs,
                webhook: config.webhook,
                webhook_tx,
                next_alert_id: 1,
                initialized: false,
                last_scanned_pon_height: None,
                node_states: HashMap::new(),
                alert_cooldowns: HashMap::new(),
                height_dedupe: HashSet::new(),
                recent_alerts: VecDeque::with_capacity(MAX_RECENT_ALERTS),
                last_snapshot: initial_snapshot,
            }),
            webhook_stats,
        }
    }

    pub fn has_targets(&self) -> bool {
        self.inner
            .lock()
            .map(|guard| !guard.targets.is_empty())
            .unwrap_or(false)
    }

    pub fn list_targets(&self) -> Vec<WatchTarget> {
        self.inner
            .lock()
            .map(|guard| guard.targets.clone())
            .unwrap_or_default()
    }

    /// Adds a watched target (persisted atomically to `<data-dir>/watchtower.json`).
    /// Returns `(target, newly_added, total_watched)`.
    pub fn add_target(
        &self,
        raw_spec: &str,
        explicit_label: Option<&str>,
    ) -> Result<(WatchTarget, bool, usize), String> {
        let target = WatchTarget::parse_with_label(raw_spec, explicit_label)?
            .with_source(WatchTargetSource::Persisted);
        let key = target.canonical_key();

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "watchtower lock poisoned".to_string())?;
        let mut newly_added = true;
        if let Some(existing) = guard.targets.iter_mut().find(|t| t.canonical_key() == key) {
            newly_added = false;
            if target.label.is_some() {
                existing.label = target.label.clone();
            }
            existing.source = WatchTargetSource::Persisted;
        } else {
            guard.targets.push(target.clone());
        }

        if let Err(err) = save_persisted_targets(&guard.data_dir, &guard.targets) {
            if newly_added {
                guard.targets.retain(|t| t.canonical_key() != key);
            }
            return Err(err);
        }

        let stored = guard
            .targets
            .iter()
            .find(|t| t.canonical_key() == key)
            .cloned()
            .unwrap_or(target);
        let total = guard.targets.len();
        guard.last_snapshot.watched_targets = total;
        Ok((stored, newly_added, total))
    }

    /// Removes a watched target by canonical target spec or friendly label, persisting to disk.
    pub fn remove_target(&self, query: &str) -> Result<(WatchTarget, usize), String> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err("target or label cannot be empty".to_string());
        }
        let parsed_key = WatchTarget::parse(trimmed).ok().map(|t| t.canonical_key());

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "watchtower lock poisoned".to_string())?;
        let pos = guard.targets.iter().position(|t| {
            let key = t.canonical_key();
            key == trimmed
                || parsed_key.as_deref() == Some(key.as_str())
                || t.label
                    .as_deref()
                    .is_some_and(|lbl| lbl.eq_ignore_ascii_case(trimmed))
        });

        let Some(idx) = pos else {
            return Err(format!("watched fluxnode target '{trimmed}' not found"));
        };
        let removed = guard.targets.remove(idx);
        if let Err(err) = save_persisted_targets(&guard.data_dir, &guard.targets) {
            guard.targets.insert(idx, removed);
            return Err(err);
        }

        // Prune tracking entries for the removed target so re-adding starts cleanly.
        let removed_key = removed.canonical_key();
        let remaining_keys: HashSet<String> = guard
            .targets
            .iter()
            .map(WatchTarget::canonical_key)
            .collect();
        if !remaining_keys.contains(&removed_key) {
            guard.node_states.remove(&removed_key);
        }

        let total = guard.targets.len();
        guard.last_snapshot.watched_targets = total;
        Ok((removed, total))
    }

    /// Evaluates the fleet against `chainstate`, emits deduplicated state-transition alerts,
    /// queues webhook notifications asynchronously, and returns the fresh snapshot + new alerts.
    pub fn refresh<S: KeyValueStore>(
        &self,
        chainstate: &ChainState<S>,
        chain_params: &ChainParams,
    ) -> Result<(WatchtowerSnapshot, Vec<WatchtowerAlert>), String> {
        self.refresh_at(chainstate, chain_params, current_unix_secs())
    }

    /// Deterministic-clock variant of `refresh` for unit tests.
    pub fn refresh_at<S: KeyValueStore>(
        &self,
        chainstate: &ChainState<S>,
        chain_params: &ChainParams,
        now_unix: u64,
    ) -> Result<(WatchtowerSnapshot, Vec<WatchtowerAlert>), String> {
        let (targets, prev_pon_height) = {
            let guard = self
                .inner
                .lock()
                .map_err(|_| "watchtower lock poisoned".to_string())?;
            (guard.targets.clone(), guard.last_scanned_pon_height)
        };

        let mut fleet = evaluate_fleet_snapshot(chainstate, chain_params, &targets)?;

        // Scan any new tip blocks since the last refresh for PoN blocks minted by watched nodes.
        let watched_collaterals: HashSet<String> = fleet
            .nodes
            .iter()
            .filter_map(|n| n.collateral.clone())
            .collect();
        let mut pon_mints: Vec<(String, i32)> = Vec::new();
        if let Some(prev_h) = prev_pon_height {
            if fleet.tip_height > prev_h && !watched_collaterals.is_empty() {
                let start_h = (prev_h + 1).max(fleet.tip_height - MAX_PON_MINT_SCAN_BACK + 1);
                for h in start_h..=fleet.tip_height {
                    if let Some(minter_collateral) = pon_block_minter_at_height(chainstate, h) {
                        let key = format!(
                            "{}:{}",
                            hash256_to_hex(&minter_collateral.hash),
                            minter_collateral.index
                        );
                        if watched_collaterals.contains(&key) {
                            pon_mints.push((key, h));
                        }
                    }
                }
            }
        }

        let mut guard = self
            .inner
            .lock()
            .map_err(|_| "watchtower lock poisoned".to_string())?;

        // Track observed PoN mints per collateral before building alerts.
        let mut mints_by_key: HashMap<String, Vec<i32>> = HashMap::new();
        for (key, h) in pon_mints {
            mints_by_key.entry(key).or_default().push(h);
        }

        let is_baseline = !guard.initialized;
        let warn_blocks = guard.confirm_warn_blocks;
        let mut new_alerts: Vec<WatchtowerAlert> = Vec::new();
        let mut active_state_keys: HashSet<String> = HashSet::with_capacity(fleet.nodes.len());

        for node in &mut fleet.nodes {
            active_state_keys.insert(node.state_key.clone());
            let prev = guard.node_states.get(&node.state_key).cloned();
            let cur_paid = node.last_paid_height.unwrap_or(0);

            let mut observed_payouts = prev.as_ref().map(|p| p.observed_payouts).unwrap_or(0);
            let mut observed_pon_mints = prev.as_ref().map(|p| p.observed_pon_mints).unwrap_or(0);
            let mut last_pon_mint_height = prev.as_ref().and_then(|p| p.last_pon_mint_height);

            // 1. State transition alerts (post-baseline, or immediate warning for low TTL).
            if let Some(prev_state) = prev.as_ref() {
                if prev_state.status != WatchNodeStatus::Dos && node.status == WatchNodeStatus::Dos
                {
                    let msg = match node.dos_eligible_in {
                        Some(blocks) => {
                            format!("entered DOS list (eligible for removal in {blocks} blocks)")
                        }
                        None => "entered DOS list".to_string(),
                    };
                    if let Some(alert) = try_record_alert(
                        &mut guard,
                        &self.webhook_stats,
                        now_unix,
                        fleet.tip_height,
                        WatchAlertKind::EnteredDos,
                        &node.state_key,
                        node.label.clone(),
                        node.tier,
                        msg,
                        None,
                    ) {
                        new_alerts.push(alert);
                    }
                } else if matches!(
                    prev_state.status,
                    WatchNodeStatus::Confirmed | WatchNodeStatus::Started
                ) && node.status == WatchNodeStatus::Missing
                {
                    if let Some(alert) = try_record_alert(
                        &mut guard,
                        &self.webhook_stats,
                        now_unix,
                        fleet.tip_height,
                        WatchAlertKind::RemovedFromList,
                        &node.state_key,
                        node.label.clone(),
                        prev_state.tier,
                        "removed from deterministic FluxNode list".to_string(),
                        None,
                    ) {
                        new_alerts.push(alert);
                    }
                } else if prev_state.status != WatchNodeStatus::Confirmed
                    && node.status == WatchNodeStatus::Confirmed
                {
                    let msg = match (node.rank, node.tier_total) {
                        (Some(rank), Some(total)) => {
                            format!("recovered to CONFIRMED (rank #{rank} / {total})")
                        }
                        _ => "recovered to CONFIRMED".to_string(),
                    };
                    if let Some(alert) = try_record_alert(
                        &mut guard,
                        &self.webhook_stats,
                        now_unix,
                        fleet.tip_height,
                        WatchAlertKind::RecoveredToConfirmed,
                        &node.state_key,
                        node.label.clone(),
                        node.tier,
                        msg,
                        None,
                    ) {
                        new_alerts.push(alert);
                    }
                }

                // 2. Payout observed (last_paid_height strictly advanced).
                if cur_paid > prev_state.last_paid_height && cur_paid > 0 {
                    let paid_h = i32::try_from(cur_paid).unwrap_or(fleet.tip_height);
                    let dedupe_key = (
                        node.state_key.clone(),
                        WatchAlertKind::PayoutReceived,
                        paid_h,
                    );
                    if !guard.height_dedupe.contains(&dedupe_key) {
                        observed_payouts = observed_payouts.saturating_add(1);
                        let msg = format!(
                            "payout received at height {cur_paid} (observed payouts: {observed_payouts})"
                        );
                        if let Some(alert) = try_record_alert(
                            &mut guard,
                            &self.webhook_stats,
                            now_unix,
                            paid_h,
                            WatchAlertKind::PayoutReceived,
                            &node.state_key,
                            node.label.clone(),
                            node.tier,
                            msg,
                            Some(paid_h),
                        ) {
                            new_alerts.push(alert);
                        }
                    }
                }
            } else if !is_baseline && node.status == WatchNodeStatus::Dos {
                // Newly matched collateral already in DOS after baseline.
                let msg = match node.dos_eligible_in {
                    Some(blocks) => {
                        format!("entered DOS list (eligible for removal in {blocks} blocks)")
                    }
                    None => "entered DOS list".to_string(),
                };
                if let Some(alert) = try_record_alert(
                    &mut guard,
                    &self.webhook_stats,
                    now_unix,
                    fleet.tip_height,
                    WatchAlertKind::EnteredDos,
                    &node.state_key,
                    node.label.clone(),
                    node.tier,
                    msg,
                    None,
                ) {
                    new_alerts.push(alert);
                }
            }

            // 3. Confirmation expiring soon warning.
            if warn_blocks > 0
                && matches!(
                    node.status,
                    WatchNodeStatus::Confirmed | WatchNodeStatus::Started
                )
            {
                if let Some(remaining) = node.blocks_until_confirm_expiry {
                    if remaining < warn_blocks {
                        let msg = format!(
                            "confirmation expires in {remaining} block(s) (threshold: {warn_blocks})"
                        );
                        if let Some(alert) = try_record_alert(
                            &mut guard,
                            &self.webhook_stats,
                            now_unix,
                            fleet.tip_height,
                            WatchAlertKind::ConfirmExpiringSoon,
                            &node.state_key,
                            node.label.clone(),
                            node.tier,
                            msg,
                            None,
                        ) {
                            new_alerts.push(alert);
                        }
                    }
                }
            }

            // 4. PoN block minted by this watched node.
            if let Some(mint_heights) = mints_by_key.get(&node.state_key) {
                for &mint_h in mint_heights {
                    let dedupe_key = (
                        node.state_key.clone(),
                        WatchAlertKind::PonBlockMinted,
                        mint_h,
                    );
                    if !guard.height_dedupe.contains(&dedupe_key) {
                        observed_pon_mints = observed_pon_mints.saturating_add(1);
                        last_pon_mint_height = Some(mint_h);
                        let msg = format!(
                            "minted PoN block at height {mint_h} (observed mints: {observed_pon_mints})"
                        );
                        if let Some(alert) = try_record_alert(
                            &mut guard,
                            &self.webhook_stats,
                            now_unix,
                            mint_h,
                            WatchAlertKind::PonBlockMinted,
                            &node.state_key,
                            node.label.clone(),
                            node.tier,
                            msg,
                            Some(mint_h),
                        ) {
                            new_alerts.push(alert);
                        }
                    }
                }
            }

            node.observed_payouts = observed_payouts;
            node.observed_pon_mints = observed_pon_mints;
            node.last_pon_mint_height = last_pon_mint_height;

            guard.node_states.insert(
                node.state_key.clone(),
                TrackedNodeState {
                    status: node.status,
                    tier: node.tier,
                    label: node.label.clone(),
                    last_paid_height: cur_paid,
                    observed_payouts,
                    observed_pon_mints,
                    last_pon_mint_height,
                },
            );
        }

        // Detect multi-match IP/address nodes that disappeared from the deterministic list.
        if !is_baseline {
            let disappeared: Vec<(String, TrackedNodeState)> = guard
                .node_states
                .iter()
                .filter(|(key, prev)| {
                    !active_state_keys.contains(*key)
                        && matches!(
                            prev.status,
                            WatchNodeStatus::Confirmed | WatchNodeStatus::Started
                        )
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            for (key, prev) in disappeared {
                if let Some(alert) = try_record_alert(
                    &mut guard,
                    &self.webhook_stats,
                    now_unix,
                    fleet.tip_height,
                    WatchAlertKind::RemovedFromList,
                    &key,
                    prev.label.clone(),
                    prev.tier,
                    "removed from deterministic FluxNode list".to_string(),
                    None,
                ) {
                    new_alerts.push(alert);
                }
                if let Some(state) = guard.node_states.get_mut(&key) {
                    state.status = WatchNodeStatus::Missing;
                }
            }
        }

        guard.initialized = true;
        guard.last_scanned_pon_height = Some(fleet.tip_height);

        let alerts_vec: Vec<WatchtowerAlert> = guard.recent_alerts.iter().cloned().collect();
        let webhook_status =
            build_webhook_status_snapshot(guard.webhook.as_ref(), &self.webhook_stats);

        let snapshot = WatchtowerSnapshot {
            tip_height: fleet.tip_height,
            tip_time: fleet.tip_time,
            pon_active: fleet.pon_active,
            block_spacing_seconds: fleet.block_spacing_seconds,
            confirm_warn_blocks: guard.confirm_warn_blocks,
            watched_targets: guard.targets.len(),
            summary: fleet.summary,
            nodes: fleet.nodes,
            alerts: alerts_vec,
            webhook: webhook_status,
        };
        guard.last_snapshot = snapshot.clone();
        Ok((snapshot, new_alerts))
    }

    /// Returns the most recently evaluated snapshot (non-blocking, safe for TUI render loop).
    pub fn snapshot(&self) -> WatchtowerSnapshot {
        match self.inner.lock() {
            Ok(guard) => {
                let mut snap = guard.last_snapshot.clone();
                snap.webhook =
                    build_webhook_status_snapshot(guard.webhook.as_ref(), &self.webhook_stats);
                snap.watched_targets = guard.targets.len();
                snap
            }
            Err(_) => WatchtowerSnapshot::default(),
        }
    }

    /// Formats a `WatchtowerSnapshot` into a stable JSON-RPC object for `getwatchtowerstatus`
    /// and `watchfluxnode "status"`.
    pub fn snapshot_to_json(snapshot: &WatchtowerSnapshot, filter: Option<&str>) -> Value {
        let filter_lower = filter.map(|f| f.trim().to_ascii_lowercase());
        let nodes: Vec<Value> = snapshot
            .nodes
            .iter()
            .filter(|node| match filter_lower.as_deref() {
                None | Some("") => true,
                Some(needle) => {
                    node.target.to_ascii_lowercase().contains(needle)
                        || node
                            .label
                            .as_deref()
                            .is_some_and(|l| l.to_ascii_lowercase().contains(needle))
                        || node
                            .collateral
                            .as_deref()
                            .is_some_and(|c| c.to_ascii_lowercase().contains(needle))
                        || node
                            .ip
                            .as_deref()
                            .is_some_and(|ip| ip.to_ascii_lowercase().contains(needle))
                        || node
                            .payment_address
                            .as_deref()
                            .is_some_and(|addr| addr.to_ascii_lowercase().contains(needle))
                }
            })
            .map(|node| {
                json!({
                    "target": node.target,
                    "label": node.label,
                    "collateral": node.collateral,
                    "ip": node.ip,
                    "payment_address": node.payment_address,
                    "tier": node.tier.as_str(),
                    "status": node.status.as_str(),
                    "rank": node.rank,
                    "tier_total": node.tier_total,
                    "est_blocks_to_payout": node.est_blocks_to_payout,
                    "est_seconds_to_payout": node.est_seconds_to_payout,
                    "est_payout_flux": node.est_payout_zatoshi.map(|zat| zat as f64 / COIN as f64),
                    "blocks_until_confirm_expiry": node.blocks_until_confirm_expiry,
                    "dos_eligible_in": node.dos_eligible_in,
                    "added_height": node.start_height,
                    "confirmed_height": node.confirmed_height,
                    "last_confirmed_height": node.last_confirmed_height,
                    "last_paid_height": node.last_paid_height,
                    "observed_payouts": node.observed_payouts,
                    "observed_pon_mints": node.observed_pon_mints,
                    "last_pon_mint_height": node.last_pon_mint_height,
                })
            })
            .collect();

        let alerts: Vec<Value> = snapshot
            .alerts
            .iter()
            .map(|alert| {
                json!({
                    "id": alert.id,
                    "timestamp": alert.timestamp,
                    "height": alert.height,
                    "kind": alert.kind.as_str(),
                    "severity": alert.severity.as_str(),
                    "node": alert.node_key,
                    "label": alert.label,
                    "tier": alert.tier.as_str(),
                    "message": alert.message,
                    "webhook_dispatched": alert.webhook_dispatched,
                })
            })
            .collect();

        json!({
            "tip_height": snapshot.tip_height,
            "tip_time": snapshot.tip_time,
            "pon_active": snapshot.pon_active,
            "block_spacing_seconds": snapshot.block_spacing_seconds,
            "confirm_warn_blocks": snapshot.confirm_warn_blocks,
            "watched_targets": snapshot.watched_targets,
            "summary": {
                "total_nodes": snapshot.summary.total_nodes,
                "confirmed": snapshot.summary.confirmed,
                "started": snapshot.summary.started,
                "dos": snapshot.summary.dos,
                "missing": snapshot.summary.missing,
            },
            "nodes": nodes,
            "alerts": alerts,
            "webhook": {
                "configured": snapshot.webhook.configured,
                "enabled": snapshot.webhook.enabled,
                "format": snapshot.webhook.format,
                "endpoint": snapshot.webhook.endpoint,
                "blocked_by_proxy": snapshot.webhook.blocked_by_proxy,
                "blocked_reason": snapshot.webhook.blocked_reason,
                "sent_count": snapshot.webhook.sent_count,
                "failed_count": snapshot.webhook.failed_count,
                "dropped_count": snapshot.webhook.dropped_count,
                "blocked_count": snapshot.webhook.blocked_count,
                "last_error": snapshot.webhook.last_error,
                "last_sent_at": snapshot.webhook.last_sent_at,
            },
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn try_record_alert(
    guard: &mut WatchtowerInner,
    webhook_stats: &Arc<Mutex<WebhookRuntimeStats>>,
    now_unix: u64,
    height: i32,
    kind: WatchAlertKind,
    node_key: &str,
    label: Option<String>,
    tier: WatchTier,
    message: String,
    height_dedupe: Option<i32>,
) -> Option<WatchtowerAlert> {
    if let Some(h) = height_dedupe {
        if !guard.height_dedupe.insert((node_key.to_string(), kind, h)) {
            return None;
        }
        // Keep dedupe set bounded over long uptimes.
        if guard.height_dedupe.len() > 2048 {
            guard.height_dedupe.clear();
            guard.height_dedupe.insert((node_key.to_string(), kind, h));
        }
    } else if let Some(&last_ts) = guard.alert_cooldowns.get(&(node_key.to_string(), kind)) {
        if now_unix.saturating_sub(last_ts) < guard.alert_cooldown_secs {
            return None;
        }
    }

    guard
        .alert_cooldowns
        .insert((node_key.to_string(), kind), now_unix);

    let id = guard.next_alert_id;
    guard.next_alert_id = guard.next_alert_id.saturating_add(1);

    let mut alert = WatchtowerAlert {
        id,
        timestamp: now_unix,
        height,
        kind,
        severity: kind.severity(),
        node_key: node_key.to_string(),
        label,
        tier,
        message,
        webhook_dispatched: false,
    };

    if let (Some(cfg), Some(tx)) = (guard.webhook.as_ref(), guard.webhook_tx.as_ref()) {
        match validate_webhook_url(&cfg.url) {
            Ok(_) => match tx.try_send(alert.clone()) {
                Ok(()) => {
                    alert.webhook_dispatched = true;
                }
                Err(TrySendError::Full(_)) => {
                    if let Ok(mut stats) = webhook_stats.lock() {
                        stats.dropped_count = stats.dropped_count.saturating_add(1);
                        stats.last_error = Some("webhook delivery queue full".to_string());
                    }
                    log_warn!(
                        "Watchtower webhook queue full; dropping alert #{}",
                        alert.id
                    );
                }
                Err(TrySendError::Disconnected(_)) => {
                    if let Ok(mut stats) = webhook_stats.lock() {
                        stats.failed_count = stats.failed_count.saturating_add(1);
                        stats.last_error = Some("webhook worker stopped".to_string());
                    }
                }
            },
            Err(reason) => {
                if let Ok(mut stats) = webhook_stats.lock() {
                    stats.blocked_count = stats.blocked_count.saturating_add(1);
                    stats.last_error = Some(reason.clone());
                }
                log_warn!(
                    "Watchtower webhook blocked for alert #{}: {reason}",
                    alert.id
                );
            }
        }
    }

    // Ring buffer: newest at front for fast RPC and TUI slicing.
    if guard.recent_alerts.len() >= MAX_RECENT_ALERTS {
        guard.recent_alerts.pop_back();
    }
    guard.recent_alerts.push_front(alert.clone());

    let display = alert
        .label
        .as_deref()
        .map(sanitize_terminal_text)
        .unwrap_or_else(|| sanitize_terminal_text(&alert.node_key));
    match alert.severity {
        AlertSeverity::Critical | AlertSeverity::Warning => {
            log_warn!(
                "Watchtower [{}] {} ({}): {}",
                alert.severity.badge(),
                display,
                alert.tier.as_str(),
                sanitize_terminal_text(&alert.message)
            );
        }
        AlertSeverity::Info => {
            log_info!(
                "Watchtower [{}] {} ({}): {}",
                alert.severity.badge(),
                display,
                alert.tier.as_str(),
                sanitize_terminal_text(&alert.message)
            );
        }
    }

    Some(alert)
}

fn spawn_webhook_worker(
    config: WebhookConfig,
    stats: Arc<Mutex<WebhookRuntimeStats>>,
) -> Sender<WatchtowerAlert> {
    let (tx, rx) = bounded::<WatchtowerAlert>(WEBHOOK_QUEUE_CAPACITY);
    let _ = std::thread::Builder::new()
        .name("fluxd-watchtower-webhook".to_string())
        .spawn(move || {
            while let Ok(alert) = rx.recv() {
                let proxy_active = crate::configured_p2p_proxy().is_some();
                match send_webhook_alert_with_proxy_flag(&config, &alert, proxy_active) {
                    Ok(_) => {
                        if let Ok(mut guard) = stats.lock() {
                            guard.sent_count = guard.sent_count.saturating_add(1);
                            guard.last_sent_at = Some(current_unix_secs());
                            guard.last_error = None;
                        }
                    }
                    Err(err) => {
                        let is_proxy_block = proxy_active
                            && validate_webhook_url_syntax(&config.url)
                                .is_ok_and(|parsed| !parsed.is_literal_loopback_ip);
                        if let Ok(mut guard) = stats.lock() {
                            if is_proxy_block {
                                guard.blocked_count = guard.blocked_count.saturating_add(1);
                            } else {
                                guard.failed_count = guard.failed_count.saturating_add(1);
                            }
                            guard.last_error = Some(err.clone());
                        }
                        log_warn!(
                            "Watchtower webhook delivery failed for alert #{}: {err}",
                            alert.id
                        );
                    }
                }
            }
        });
    tx
}

fn build_webhook_status_snapshot(
    webhook: Option<&WebhookConfig>,
    stats: &Arc<Mutex<WebhookRuntimeStats>>,
) -> WebhookStatusSnapshot {
    let runtime = stats.lock().ok();
    let (sent_count, failed_count, dropped_count, blocked_count, last_error, last_sent_at) =
        match runtime {
            Some(g) => (
                g.sent_count,
                g.failed_count,
                g.dropped_count,
                g.blocked_count,
                g.last_error.clone(),
                g.last_sent_at,
            ),
            None => (0, 0, 0, 0, None, None),
        };

    let Some(cfg) = webhook else {
        return WebhookStatusSnapshot::default();
    };

    let proxy_active = crate::configured_p2p_proxy().is_some();
    let syntax = validate_webhook_url_syntax(&cfg.url);
    let (enabled, blocked_by_proxy, blocked_reason) = match &syntax {
        Ok(parsed) if proxy_active && !parsed.is_literal_loopback_ip => (
            false,
            true,
            Some(
                "webhook blocked while --tor/--proxy privacy mode is active (use a literal loopback IP such as 127.0.0.1 or [::1])"
                    .to_string(),
            ),
        ),
        Ok(_) => (true, false, None),
        Err(err) => (false, false, Some(err.clone())),
    };

    WebhookStatusSnapshot {
        configured: true,
        enabled,
        format: Some(cfg.format.resolve(&cfg.url).as_str().to_string()),
        endpoint: Some(redact_webhook_url(&cfg.url)),
        blocked_by_proxy,
        blocked_reason,
        sent_count,
        failed_count,
        dropped_count,
        blocked_count,
        last_error,
        last_sent_at,
    }
}

fn pon_block_minter_at_height<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    height: i32,
) -> Option<OutPoint> {
    let hash = chainstate.height_hash(height).ok()??;
    let header = if let Some(bytes) = chainstate.block_header_bytes(&hash).ok().flatten() {
        BlockHeader::consensus_decode(&bytes).ok()?
    } else {
        let loc = chainstate.block_location(&hash).ok()??;
        let block_bytes = chainstate.read_block(loc).ok()?;
        BlockHeader::consensus_decode_prefix(&block_bytes).ok()?
    };
    if header.is_pon() {
        Some(header.nodes_collateral)
    } else {
        None
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Background monitor task that refreshes `WatchtowerEngine` on every newly connected tip block
/// or periodic 15-second tick whenever watched targets exist.
pub async fn watchtower_loop<S: KeyValueStore + Send + Sync + 'static>(
    engine: Arc<WatchtowerEngine>,
    chainstate: Arc<ChainState<S>>,
    chain_params: Arc<ChainParams>,
    block_notify: Arc<Notify>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let tick = Duration::from_secs(WATCHTOWER_TICK_INTERVAL_SECS);
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        if engine.has_targets() {
            let eng = Arc::clone(&engine);
            let cs = Arc::clone(&chainstate);
            let params = Arc::clone(&chain_params);
            match tokio::task::spawn_blocking(move || eng.refresh(cs.as_ref(), params.as_ref()))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    log_warn!("Watchtower refresh failed: {err}");
                }
                Err(err) => {
                    log_warn!("Watchtower refresh worker failed: {err}");
                }
            }
        }
        tokio::select! {
            _ = block_notify.notified() => {}
            _ = tokio::time::sleep(tick) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

/// Compact human-readable ETA formatter (e.g. `21m`, `4h 15m`, `2d 3h`).
pub fn format_eta_compact(seconds: u64) -> String {
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m");
    }
    let hours = minutes / 60;
    let rem_min = minutes % 60;
    if hours < 24 {
        if rem_min == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {rem_min}m")
        }
    } else {
        let days = hours / 24;
        let rem_hours = hours % 24;
        if rem_hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d {rem_hours}h")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_chainstate::flatfiles::FlatFileStore;
    use fluxd_chainstate::index::HeaderEntry;
    use fluxd_consensus::params::chain_params;
    use fluxd_fluxnode::storage::dedupe_key;
    use fluxd_primitives::block::PON_VERSION;
    use fluxd_primitives::encoding::{Encodable, Encoder};
    use fluxd_storage::memory::MemoryStore;
    use fluxd_storage::{Column, WriteBatch};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-watchtower-test-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn test_chainstate(dir: &Path) -> (ChainState<MemoryStore>, Arc<MemoryStore>) {
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 1024 * 1024).expect("blocks store");
        let undo = FlatFileStore::new(dir.join("undo"), 1024 * 1024).expect("undo store");
        (ChainState::new(Arc::clone(&store), blocks, undo), store)
    }

    fn outpoint_key(outpoint: &OutPoint) -> Vec<u8> {
        let mut enc = Encoder::new();
        outpoint.consensus_encode(&mut enc);
        enc.into_inner()
    }

    fn set_chain_tip(
        store: &Arc<MemoryStore>,
        height: i32,
        time: u32,
        pon_minter: Option<OutPoint>,
    ) {
        let mut hash = [0u8; 32];
        hash[0..4].copy_from_slice(&height.to_le_bytes());
        hash[31] = 0x5a;
        let entry = HeaderEntry {
            prev_hash: [0u8; 32],
            skip_hash: [0u8; 32],
            height,
            time,
            bits: 0x1f07ffff,
            chainwork: [0u8; 32],
            status: 0x03,
        };
        let mut batch = WriteBatch::new();
        let idx = fluxd_chainstate::index::ChainIndex::new(Arc::clone(store));
        idx.put_header(&mut batch, &hash, &entry);
        idx.set_height_hash(&mut batch, height, &hash);
        idx.set_best_header(&mut batch, &hash);
        idx.set_best_block(&mut batch, &hash);
        if let Some(collateral) = pon_minter {
            let header = BlockHeader {
                version: PON_VERSION,
                prev_block: [0u8; 32],
                merkle_root: [0u8; 32],
                final_sapling_root: [0u8; 32],
                time,
                bits: 0x1f07ffff,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: collateral,
                block_sig: vec![0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01],
            };
            batch.put(Column::BlockHeader, hash, header.consensus_encode());
        }
        store.write_batch(&batch).expect("write tip");
    }

    fn put_fluxnode_record(
        store: &MemoryStore,
        record: &FluxnodeRecord,
        collateral_pubkey: Option<&[u8]>,
    ) {
        let mut batch = WriteBatch::new();
        if let Some(pk) = collateral_pubkey {
            let key = dedupe_key(pk);
            batch.put(Column::FluxnodeKey, key.0, pk);
        }
        batch.put(
            Column::Fluxnode,
            outpoint_key(&record.collateral),
            record.encode(),
        );
        store.write_batch(&batch).expect("write node");
    }

    fn delete_fluxnode_record(store: &MemoryStore, outpoint: &OutPoint) {
        store
            .delete(Column::Fluxnode, &outpoint_key(outpoint))
            .expect("delete node");
    }

    fn make_record(
        seed: u8,
        tier: u8,
        status: FluxnodeStatus,
        start_height: u32,
        confirmed_height: u32,
        last_confirmed_height: u32,
        last_paid_height: u32,
        ip: &str,
    ) -> (FluxnodeRecord, Vec<u8>) {
        let mut pubkey = vec![0x02; 33];
        pubkey[1] = seed;
        pubkey[32] = tier;
        let pk_key = dedupe_key(&pubkey);
        let record = FluxnodeRecord {
            collateral: OutPoint {
                hash: [seed; 32],
                index: 0,
            },
            status,
            tier,
            start_height,
            confirmed_height,
            last_confirmed_height,
            last_paid_height,
            collateral_value: match tier {
                1 => 1_000 * COIN,
                2 => 12_500 * COIN,
                _ => 40_000 * COIN,
            },
            operator_pubkey: pk_key,
            collateral_pubkey: Some(pk_key),
            p2sh_script: None,
            delegates: None,
            ip: ip.to_string(),
            ip_raw: None,
        };
        (record, pubkey)
    }

    #[test]
    fn parses_targets_and_persists_atomically() {
        let dir = temp_dir("persist");
        let txid = "aa".repeat(32);
        let t1 = WatchTarget::parse(&format!("eu-stratus={txid}:1")).expect("collateral target");
        assert_eq!(t1.label.as_deref(), Some("eu-stratus"));
        assert_eq!(t1.kind.kind_name(), "collateral");

        let t2 = WatchTarget::parse("us-nimbus=203.0.113.10:16125").expect("ip:port target");
        assert_eq!(t2.label.as_deref(), Some("us-nimbus"));
        assert_eq!(t2.canonical_key(), "203.0.113.10:16125");

        let t3 = WatchTarget::parse("203.0.113.11").expect("bare ip target");
        assert_eq!(t3.canonical_key(), "203.0.113.11");

        let params = chain_params(Network::Mainnet);
        let addr = params.funding.dev_fund_address;
        let t4 = WatchTarget::parse(&format!("treasury={addr}")).expect("address target");
        assert_eq!(t4.kind.kind_name(), "payment_address");
        assert_eq!(t4.canonical_key(), addr);

        assert!(WatchTarget::parse("not-a-valid-target").is_err());
        assert!(WatchTarget::parse("dead:1").is_err());
        assert!(WatchTarget::parse("=203.0.113.10").is_err());

        save_persisted_targets(&dir, &[t1.clone(), t2.clone(), t3.clone(), t4.clone()])
            .expect("save targets");
        let loaded = load_persisted_targets(&dir).expect("load targets");
        assert_eq!(loaded, vec![t1, t2, t3, t4]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deterministic_rank_eta_and_confirm_ttl_across_tiers() {
        let dir = temp_dir("ranks");
        let (cs, store) = test_chainstate(&dir);
        let params = chain_params(Network::Mainnet);
        // Post-PoN mainnet tip (PoN activates at 2_020_000, 30s blocks, 640-block confirm window).
        let tip_height = 2_100_000;
        set_chain_tip(&store, tip_height, 1_760_000_000, None);

        // 3 Cumulus nodes: seed 0x10 paid at 2_099_000 (#1), seed 0x20 never paid confirmed at 2_099_500 (#2),
        // seed 0x30 paid at 2_099_500 (#3 — same height, has_last_paid=true sorts after false!).
        let (c1, pk1) = make_record(
            0x10,
            1,
            FluxnodeStatus::Confirmed,
            2_090_000,
            2_090_010,
            2_099_900,
            2_099_000,
            "198.51.100.1:16125",
        );
        let (c2, pk2) = make_record(
            0x20,
            1,
            FluxnodeStatus::Confirmed,
            2_099_490,
            2_099_500,
            2_099_950,
            0,
            "198.51.100.2:16125",
        );
        let (c3, pk3) = make_record(
            0x30,
            1,
            FluxnodeStatus::Confirmed,
            2_090_000,
            2_090_010,
            2_099_400,
            2_099_500,
            "198.51.100.3:16125",
        );
        // 2 Nimbus nodes: seed 0x40 paid at 2_098_000 (#1), seed 0x50 paid at 2_099_900 (#2).
        let (n1, pk4) = make_record(
            0x40,
            2,
            FluxnodeStatus::Confirmed,
            2_090_000,
            2_090_010,
            2_099_800,
            2_098_000,
            "198.51.100.4:16125",
        );
        let (n2, pk5) = make_record(
            0x50,
            2,
            FluxnodeStatus::Confirmed,
            2_090_000,
            2_090_010,
            2_099_800,
            2_099_900,
            "198.51.100.5:16125",
        );
        // 1 Stratus node in Confirmed + 1 Stratus node in DOS.
        let (s1, pk6) = make_record(
            0x60,
            3,
            FluxnodeStatus::Confirmed,
            2_090_000,
            2_090_010,
            2_099_990,
            2_099_200,
            "198.51.100.6:16125",
        );
        let (s_dos, pk7) = make_record(
            0x70,
            3,
            FluxnodeStatus::DosProtection,
            2_099_800,
            0,
            0,
            0,
            "198.51.100.7:16125",
        );

        for (rec, pk) in [
            (&c1, &pk1),
            (&c2, &pk2),
            (&c3, &pk3),
            (&n1, &pk4),
            (&n2, &pk5),
            (&s1, &pk6),
            (&s_dos, &pk7),
        ] {
            put_fluxnode_record(&store, rec, Some(pk));
        }

        let s1_addr = derive_payment_address(&cs, &s1, &params).expect("s1 payment address");
        let targets = vec![
            WatchTarget::parse(&format!("cum-3={}:0", hash256_to_hex(&c3.collateral.hash)))
                .unwrap(),
            WatchTarget::parse("nim-2=198.51.100.5").unwrap(),
            WatchTarget::parse(&format!("str-1={s1_addr}")).unwrap(),
            WatchTarget::parse(&format!(
                "dos-node={}:0",
                hash256_to_hex(&s_dos.collateral.hash)
            ))
            .unwrap(),
            WatchTarget::parse(&format!("missing-node={}:0", "ff".repeat(32))).unwrap(),
        ];

        let snap = evaluate_fleet_snapshot(&cs, &params, &targets).expect("evaluate fleet");
        assert!(snap.pon_active);
        assert_eq!(snap.block_spacing_seconds, 30);
        assert_eq!(snap.tier_totals, [3, 2, 1]);
        assert_eq!(snap.summary.total_nodes, 5);
        assert_eq!(snap.summary.confirmed, 3);
        assert_eq!(snap.summary.dos, 1);
        assert_eq!(snap.summary.missing, 1);

        // cum-3: rank #3 / 3 -> 3 blocks * 30s = 90s; last_confirmed=2_099_400 -> expire at 2_100_041 -> 41 blocks left.
        let cum3 = &snap.nodes[0];
        assert_eq!(cum3.tier, WatchTier::Cumulus);
        assert_eq!(cum3.status, WatchNodeStatus::Confirmed);
        assert_eq!(cum3.rank, Some(3));
        assert_eq!(cum3.tier_total, Some(3));
        assert_eq!(cum3.est_blocks_to_payout, Some(3));
        assert_eq!(cum3.est_seconds_to_payout, Some(90));
        assert_eq!(cum3.blocks_until_confirm_expiry, Some(41));

        // nim-2: rank #2 / 2 -> 2 blocks * 30s = 60s.
        let nim2 = &snap.nodes[1];
        assert_eq!(nim2.tier, WatchTier::Nimbus);
        assert_eq!(nim2.rank, Some(2));
        assert_eq!(nim2.tier_total, Some(2));
        assert_eq!(nim2.est_blocks_to_payout, Some(2));
        assert_eq!(nim2.est_seconds_to_payout, Some(60));

        // str-1 matched via payment address: rank #1 / 1 -> 1 block * 30s = 30s.
        let str1 = &snap.nodes[2];
        assert_eq!(str1.tier, WatchTier::Stratus);
        assert_eq!(str1.rank, Some(1));
        assert_eq!(str1.tier_total, Some(1));
        assert_eq!(str1.est_blocks_to_payout, Some(1));
        assert_eq!(str1.est_seconds_to_payout, Some(30));

        // dos-node: DOS status, eligible in 720 - 200 = 520 blocks.
        let dos_node = &snap.nodes[3];
        assert_eq!(dos_node.status, WatchNodeStatus::Dos);
        assert_eq!(dos_node.dos_eligible_in, Some(520));
        assert_eq!(dos_node.rank, None);

        // missing-node: Missing status.
        assert_eq!(snap.nodes[4].status, WatchNodeStatus::Missing);

        // Pre-PoN block spacing test (120s on mainnet before 2_020_000).
        set_chain_tip(&store, 1_900_000, 1_700_000_000, None);
        let pre_pon = evaluate_fleet_snapshot(&cs, &params, &targets[..1]).expect("pre-pon");
        assert!(!pre_pon.pon_active);
        assert_eq!(pre_pon.block_spacing_seconds, 120);
        assert_eq!(pre_pon.nodes[0].est_seconds_to_payout, Some(3 * 120));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_transitions_pon_mint_payout_and_cooldown_deduplication() {
        let dir = temp_dir("transitions");
        let (cs, store) = test_chainstate(&dir);
        let params = chain_params(Network::Mainnet);
        let tip = 2_100_000;
        set_chain_tip(&store, tip, 1_760_000_000, None);

        let (mut rec, pk) = make_record(
            0x21,
            3,
            FluxnodeStatus::Confirmed,
            2_090_000,
            2_090_010,
            2_099_900,
            2_098_000,
            "198.51.100.21:16125",
        );
        put_fluxnode_record(&store, &rec, Some(&pk));

        let target =
            WatchTarget::parse(&format!("alpha={}:0", hash256_to_hex(&rec.collateral.hash)))
                .unwrap();
        let engine = WatchtowerEngine::load_or_new(
            dir.clone(),
            WatchtowerConfig {
                initial_targets: vec![target],
                webhook: None,
                confirm_warn_blocks: 60,
                alert_cooldown_secs: 300,
            },
        );

        // Baseline refresh establishes state with zero spurious alerts (TTL = 541 >= 60).
        let (snap0, alerts0) = engine.refresh_at(&cs, &params, 1_000).expect("baseline");
        assert!(alerts0.is_empty());
        assert_eq!(snap0.nodes[0].status, WatchNodeStatus::Confirmed);

        // 1. Advance tip so TTL drops to 41 (< 60) -> ConfirmExpiringSoon fires once.
        set_chain_tip(&store, 2_100_500, 1_760_015_000, None);
        let (_, alerts1) = engine.refresh_at(&cs, &params, 1_030).expect("expiring");
        assert_eq!(alerts1.len(), 1);
        assert_eq!(alerts1[0].kind, WatchAlertKind::ConfirmExpiringSoon);

        // Cooldown deduplication: refreshing 60s later (< 300s) does NOT emit duplicate warning.
        let (_, alerts1_dup) = engine.refresh_at(&cs, &params, 1_090).expect("dedupe");
        assert!(alerts1_dup.is_empty());

        // After cooldown (300s+) warning can re-fire if still expiring.
        let (_, alerts1_after) = engine
            .refresh_at(&cs, &params, 1_331)
            .expect("after cooldown");
        assert_eq!(alerts1_after.len(), 1);
        assert_eq!(alerts1_after[0].kind, WatchAlertKind::ConfirmExpiringSoon);

        // 2. Refresh confirm + receive payout + mint PoN block at height 2_100_501!
        rec.last_confirmed_height = 2_100_501;
        rec.last_paid_height = 2_100_501;
        put_fluxnode_record(&store, &rec, Some(&pk));
        set_chain_tip(
            &store,
            2_100_501,
            1_760_015_030,
            Some(rec.collateral.clone()),
        );
        let (snap2, alerts2) = engine.refresh_at(&cs, &params, 1_360).expect("payout+mint");
        assert!(alerts2
            .iter()
            .any(|a| a.kind == WatchAlertKind::PayoutReceived));
        assert!(alerts2
            .iter()
            .any(|a| a.kind == WatchAlertKind::PonBlockMinted));
        assert_eq!(snap2.nodes[0].observed_payouts, 1);
        assert_eq!(snap2.nodes[0].observed_pon_mints, 1);
        assert_eq!(snap2.nodes[0].last_pon_mint_height, Some(2_100_501));

        // 3. Confirmed -> Dos emits EnteredDos.
        rec.status = FluxnodeStatus::DosProtection;
        put_fluxnode_record(&store, &rec, Some(&pk));
        set_chain_tip(&store, 2_100_502, 1_760_015_060, None);
        let (_, alerts3) = engine.refresh_at(&cs, &params, 1_400).expect("dos");
        assert_eq!(alerts3.len(), 1);
        assert_eq!(alerts3[0].kind, WatchAlertKind::EnteredDos);

        // 4. Dos -> Confirmed emits RecoveredToConfirmed.
        rec.status = FluxnodeStatus::Confirmed;
        rec.last_confirmed_height = 2_100_503;
        put_fluxnode_record(&store, &rec, Some(&pk));
        set_chain_tip(&store, 2_100_503, 1_760_015_090, None);
        let (_, alerts4) = engine.refresh_at(&cs, &params, 1_430).expect("recovered");
        assert_eq!(alerts4.len(), 1);
        assert_eq!(alerts4[0].kind, WatchAlertKind::RecoveredToConfirmed);

        // 5. Confirmed -> Missing emits RemovedFromList.
        delete_fluxnode_record(&store, &rec.collateral);
        set_chain_tip(&store, 2_100_504, 1_760_015_120, None);
        let (_, alerts5) = engine.refresh_at(&cs, &params, 1_460).expect("removed");
        assert_eq!(alerts5.len(), 1);
        assert_eq!(alerts5[0].kind, WatchAlertKind::RemovedFromList);

        let final_snap = engine.snapshot();
        assert!(final_snap.alerts.len() >= 6);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn webhook_formatting_https_enforcement_tor_fail_closed_and_loopback_delivery() {
        let alert = WatchtowerAlert {
            id: 7,
            timestamp: 1_760_000_000,
            height: 2_100_123,
            kind: WatchAlertKind::EnteredDos,
            severity: AlertSeverity::Critical,
            node_key: format!("{}:0", "aa".repeat(32)),
            label: Some("stratus-eu".to_string()),
            tier: WatchTier::Stratus,
            message: "entered DOS list".to_string(),
            webhook_dispatched: false,
        };

        // Format auto-detection: Discord, Slack, Generic.
        let discord_url = "https://discord.com/api/webhooks/12345/secret-token";
        let discord_payload = format_webhook_payload(WebhookFormat::Auto, discord_url, &alert);
        assert!(discord_payload
            .get("content")
            .and_then(Value::as_str)
            .unwrap()
            .contains("stratus-eu"));
        assert!(discord_payload.get("text").is_none());

        let slack_url = "https://hooks.slack.com/services/T00/B00/SECRET";
        let slack_payload = format_webhook_payload(WebhookFormat::Auto, slack_url, &alert);
        assert!(slack_payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap()
            .contains("CRITICAL"));
        assert!(slack_payload.get("content").is_none());

        let generic_url = "https://ntfy.example.org/flux-alerts";
        let generic_payload = format_webhook_payload(WebhookFormat::Auto, generic_url, &alert);
        assert_eq!(generic_payload["source"], "fluxd-watchtower");
        assert_eq!(generic_payload["event"], "entered_dos");
        assert_eq!(generic_payload["severity"], "critical");
        assert_eq!(generic_payload["tier"], "STRATUS");

        // Redaction hides bearer tokens in URL paths.
        assert_eq!(
            redact_webhook_url(discord_url),
            "https://discord.com/<redacted>"
        );

        // HTTPS enforcement: reject plaintext non-loopback HTTP, allow loopback HTTP and clearnet HTTPS.
        assert!(validate_webhook_url_syntax("http://discord.com/api/webhooks/1/2").is_err());
        assert!(validate_webhook_url_syntax("http://example.com/hook").is_err());
        assert!(validate_webhook_url_syntax("ftp://example.com/hook").is_err());
        assert!(validate_webhook_url_syntax("https://example.com/hook").is_ok());
        assert!(validate_webhook_url_syntax("http://127.0.0.1:9999/hook").is_ok());
        assert!(validate_webhook_url_syntax("http://[::1]:9999/hook").is_ok());
        assert!(validate_webhook_url_syntax("http://localhost:9999/hook").is_ok());

        // Hard privacy invariant: fail closed under Tor/proxy for ANY non-loopback HTTPS URL!
        let tor_refused = send_webhook_alert_with_proxy_flag(
            &WebhookConfig {
                url: discord_url.to_string(),
                format: WebhookFormat::Auto,
            },
            &alert,
            true,
        );
        let err = tor_refused.expect_err("non-loopback webhook must fail closed under Tor/proxy");
        assert!(
            err.contains("--tor/--proxy"),
            "unexpected Tor block error: {err}"
        );

        // Loopback mock HTTP webhook delivery succeeds (even when proxy_active=true!).
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut content_length = 0usize;
            let mut request_line = String::new();
            reader.read_line(&mut request_line).expect("req line");
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).expect("read body");
            let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            stream.write_all(resp.as_bytes()).expect("write resp");
            (request_line, String::from_utf8(body).expect("utf8 body"))
        });

        let status = send_webhook_alert_with_proxy_flag(
            &WebhookConfig {
                url: format!("http://{addr}/notify"),
                format: WebhookFormat::Generic,
            },
            &alert,
            true,
        )
        .expect("loopback delivery succeeds under proxy");
        assert_eq!(status, 204);

        let (req_line, received_body) = server.join().expect("server thread");
        assert!(req_line.starts_with("POST /notify HTTP/1.1"));
        let received_json: Value = serde_json::from_str(&received_body).expect("json body");
        assert_eq!(received_json["event"], "entered_dos");
        assert_eq!(received_json["label"], "stratus-eu");
        assert_eq!(received_json["height"], 2_100_123);
    }

    #[test]
    fn watchtower_proxy_mode_requires_literal_loopback_ip_and_rejects_localhost() {
        // Under proxy/Tor mode, hostname "localhost" must be rejected (no OS DNS / /etc/hosts).
        let localhost_http =
            validate_webhook_url_with_proxy_flag("http://localhost:8080/hook", true)
                .expect_err("http://localhost:8080/hook must be rejected under proxy mode");
        assert!(
            localhost_http.contains("literal loopback IP"),
            "unexpected error: {localhost_http}"
        );
        assert!(
            validate_webhook_url_with_proxy_flag("https://localhost:8080/hook", true).is_err(),
            "https://localhost:8080/hook must also be rejected under proxy mode"
        );
        assert!(
            validate_webhook_url_with_proxy_flag("http://[::ffff:127.0.0.1]:8080/hook", true)
                .is_err(),
            "IPv4-mapped IPv6 address must be rejected under strict IpAddr::is_loopback() check"
        );
        assert!(
            validate_webhook_url_with_proxy_flag("http://127.0.0.1#.example.net/hook", true)
                .is_err(),
            "URL fragment '#' must be rejected to prevent validator/client host parser differentials"
        );
        assert!(
            validate_webhook_url_with_proxy_flag("https://127.0.0.1#.example.net/hook", false)
                .is_err(),
            "URL fragment '#' must be rejected even outside Tor mode"
        );

        // Literal IPv4 and IPv6 loopback addresses remain allowed under proxy mode.
        let v4 = validate_webhook_url_with_proxy_flag("http://127.0.0.1:8080/hook", true)
            .expect("http://127.0.0.1:8080/hook must be allowed under proxy mode");
        assert!(v4.is_literal_loopback_ip);
        let v6 = validate_webhook_url_with_proxy_flag("http://[::1]:8080/hook", true)
            .expect("http://[::1]:8080/hook must be allowed under proxy mode");
        assert!(v6.is_literal_loopback_ip);

        // Sending directly with proxy_active=true also fails closed before DNS/connect.
        let alert = WatchtowerAlert {
            id: 2,
            timestamp: 1_700_000_001,
            height: 2_100_124,
            kind: WatchAlertKind::EnteredDos,
            severity: AlertSeverity::Critical,
            node_key: "ab".repeat(32) + ":0",
            label: Some("local-relay".to_string()),
            tier: WatchTier::Cumulus,
            message: "test".to_string(),
            webhook_dispatched: false,
        };
        assert!(send_webhook_alert_with_proxy_flag(
            &WebhookConfig {
                url: "http://localhost:8080/hook".to_string(),
                format: WebhookFormat::Generic,
            },
            &alert,
            true,
        )
        .is_err());

        // Clearnet mode (proxy_active=false) continues allowing http://localhost.
        assert!(validate_webhook_url_with_proxy_flag("http://localhost:8080/hook", false).is_ok());
    }

    #[test]
    fn watchtower_bracketed_ipv6_avoids_minreq_parser_differential_and_delivers_directly() {
        // https://[::1] must be rejected in both privacy and clearnet modes so minreq 3.0.0
        // never splits `[::1]` on `:` and issues OS DNS for `[`.
        for proxy_active in [true, false] {
            let err = validate_webhook_url_with_proxy_flag("https://[::1]:8443/hook", proxy_active)
                .expect_err("https://[::1] must be rejected");
            assert!(
                err.contains("IPv6"),
                "unexpected https://[::1] error: {err}"
            );
        }

        // http://[::1] parses into a pre-validated SocketAddr and delivers over a direct
        // TcpStream without calling minreq or OS DNS.
        let v6 = validate_webhook_url_with_proxy_flag("http://[::1]:8080/hook", true)
            .expect("http://[::1] validated");
        assert_eq!(
            v6.literal_addr,
            Some("[::1]:8080".parse::<std::net::SocketAddr>().unwrap())
        );

        let Ok(listener) = TcpListener::bind("[::1]:0") else {
            // Host environment has IPv6 loopback disabled; parser assertions above already ran.
            return;
        };
        let addr = listener.local_addr().expect("v6 local addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept v6");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            reader.read_line(&mut req_line).expect("req line");
            let mut host_hdr = String::new();
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("header");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("host") {
                        host_hdr = v.trim().to_string();
                    } else if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).expect("body");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .expect("write resp");
            (req_line, host_hdr, String::from_utf8(body).expect("utf8"))
        });

        let alert = WatchtowerAlert {
            id: 9,
            timestamp: 1_760_000_123,
            height: 2_100_200,
            kind: WatchAlertKind::PayoutReceived,
            severity: AlertSeverity::Info,
            node_key: format!("{}:0", "bb".repeat(32)),
            label: Some("v6-node".to_string()),
            tier: WatchTier::Nimbus,
            message: "ipv6 loopback direct delivery".to_string(),
            webhook_dispatched: false,
        };
        let status = send_webhook_alert_with_proxy_flag(
            &WebhookConfig {
                url: format!("http://[::1]:{}/hook?k=1", addr.port()),
                format: WebhookFormat::Generic,
            },
            &alert,
            true,
        )
        .expect("direct http://[::1] webhook delivery succeeds in privacy mode");
        assert_eq!(status, 200);

        let (req_line, host_hdr, body) = server.join().expect("server thread");
        assert_eq!(req_line.trim(), "POST /hook?k=1 HTTP/1.1");
        assert_eq!(host_hdr, format!("[::1]:{}", addr.port()));
        let parsed: Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["label"], "v6-node");
    }
}
