use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::{validate_mempool_transaction, ValidationFlags};
use fluxd_consensus::constants::{
    COINBASE_MATURITY, MAX_BLOCK_SIGOPS, MAX_BLOCK_SIZE, TX_EXPIRING_SOON_THRESHOLD,
};
use fluxd_consensus::money::{money_range, MAX_MONEY};
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::upgrades::{current_epoch_branch_id, network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{
    FluxnodeStartVariantV6, FluxnodeTx, FluxnodeTxV5, FluxnodeTxV6, Transaction,
};
use fluxd_script::interpreter::{
    is_p2sh, p2sh_sigop_count, script_sigop_count, verify_script_with_precomputed,
    BLOCK_SCRIPT_VERIFY_FLAGS, STANDARD_SCRIPT_VERIFY_FLAGS,
};
use fluxd_script::sighash::PrecomputedTransactionData;
use fluxd_script::standard::{classify_script_pubkey, ScriptType};
use fluxd_shielded::verify_transaction;

use crate::stats::hash256_to_hex;

pub(crate) mod reorg;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MempoolErrorKind {
    AlreadyInMempool,
    ConflictingInput,
    InsufficientFee,
    MissingInput,
    MempoolFull,
    NonStandard,
    InvalidTransaction,
    InvalidScript,
    InvalidShielded,
    Internal,
}

#[derive(Clone, Debug)]
pub struct MempoolError {
    pub kind: MempoolErrorKind,
    pub message: String,
    pub missing_inputs: Vec<OutPoint>,
}

impl MempoolError {
    pub fn new(kind: MempoolErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            missing_inputs: Vec::new(),
        }
    }

    pub fn missing_inputs(missing_inputs: Vec<OutPoint>) -> Self {
        Self {
            kind: MempoolErrorKind::MissingInput,
            message: "missing inputs".to_string(),
            missing_inputs,
        }
    }
}

impl std::fmt::Display for MempoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for MempoolError {}

pub const BIP125_MAX_REPLACEMENT_CANDIDATES: usize = 100;
pub const MAX_MEMPOOL_ANCESTORS: usize = 25;
pub const MAX_MEMPOOL_DESCENDANTS: usize = 25;
pub const MAX_ANCESTOR_PACKAGE_BYTES: usize = 101 * 1024;
pub const MAX_DESCENDANT_PACKAGE_BYTES: usize = 101 * 1024;
pub const MAX_RECENT_REJECTS: usize = 16_384;
pub const MAX_ORPHAN_PARENTS_PER_TX: usize = 64;

const TX_VERIFY_BURST_UNITS: f64 = 50_000.0;
const TX_VERIFY_REFILL_PER_SEC: f64 = 5_000.0;
const TX_VERIFY_MAX_DEBT_UNITS: f64 = 250_000.0;
const TX_VERIFY_LOOPBACK_BURST_UNITS: f64 = 150_000.0;
const TX_VERIFY_LOOPBACK_REFILL_PER_SEC: f64 = 15_000.0;
const MAX_VERIFY_BUDGET_BUCKETS: usize = 4096;

/// Estimates relative verification CPU cost units for a decoded transaction before running
/// expensive script and Groth16 proof checks.
pub fn estimate_tx_verify_cost(tx: &Transaction, raw_len: usize) -> u64 {
    let mut cost: u64 = 10u64.saturating_add((raw_len as u64) / 1024);
    cost = cost.saturating_add((tx.vin.len() as u64).saturating_mul(5));
    for input in &tx.vin {
        let sigops = script_sigop_count(&input.script_sig, false) as u64;
        cost = cost.saturating_add(sigops.saturating_mul(5));
    }
    for output in &tx.vout {
        let sigops = script_sigop_count(&output.script_pubkey, false) as u64;
        cost = cost.saturating_add(sigops.saturating_mul(2));
    }
    cost = cost.saturating_add((tx.shielded_spends.len() as u64).saturating_mul(200));
    cost = cost.saturating_add((tx.shielded_outputs.len() as u64).saturating_mul(150));
    cost = cost.saturating_add((tx.join_splits.len() as u64).saturating_mul(400));
    if tx.fluxnode.is_some() {
        cost = cost.saturating_add(25);
    }
    cost
}

#[derive(Clone, Copy, Debug)]
struct VerifyTokenBucket {
    tokens: f64,
    last_refill: Instant,
    burst: f64,
    refill_per_sec: f64,
    max_debt: f64,
}

impl VerifyTokenBucket {
    fn new_at(burst: f64, refill_per_sec: f64, max_debt: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            last_refill: now,
            burst,
            refill_per_sec,
            max_debt,
        }
    }

    fn refill_at(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.burst);
            self.last_refill = now;
        }
    }

    fn try_consume_at(&mut self, cost: u64, now: Instant) -> bool {
        self.refill_at(now);
        let charge = (cost.max(1)) as f64;
        let required = charge.min(self.burst);
        if self.tokens < required {
            return false;
        }
        self.tokens = (self.tokens - charge).max(-self.max_debt);
        true
    }
}

/// Per-connection verification work token bucket (used alongside `TxVerifyLimiter` so
/// individual loopback/Tor sessions are also individually bounded).
pub struct PeerVerifyBudget {
    bucket: VerifyTokenBucket,
}

impl PeerVerifyBudget {
    pub fn new() -> Self {
        Self::new_at(Instant::now())
    }

    pub fn new_at(now: Instant) -> Self {
        Self {
            bucket: VerifyTokenBucket::new_at(
                TX_VERIFY_BURST_UNITS,
                TX_VERIFY_REFILL_PER_SEC,
                TX_VERIFY_MAX_DEBT_UNITS,
                now,
            ),
        }
    }

    pub fn try_consume(&mut self, cost: u64) -> bool {
        self.try_consume_at(cost, Instant::now())
    }

    pub fn try_consume_at(&mut self, cost: u64, now: Instant) -> bool {
        self.bucket.try_consume_at(cost, now)
    }
}

impl Default for PeerVerifyBudget {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Default)]
struct TxVerifyLimiterInner {
    per_ip: HashMap<IpAddr, VerifyTokenBucket>,
    loopback: Option<VerifyTokenBucket>,
}

/// Shared cross-connection verification work limiter keyed by canonical peer IP so a peer
/// cannot multiply verification CPU consumption by opening multiple sockets or reconnecting.
#[derive(Default)]
pub struct TxVerifyLimiter {
    inner: Mutex<TxVerifyLimiterInner>,
}

impl TxVerifyLimiter {
    pub fn try_consume(&self, ip: IpAddr, cost: u64) -> bool {
        self.try_consume_at(ip, cost, Instant::now())
    }

    pub fn try_consume_at(&self, ip: IpAddr, cost: u64, now: Instant) -> bool {
        let canonical = crate::peer_book::canonical_ip(ip);
        let Ok(mut guard) = self.inner.lock() else {
            return false;
        };
        if canonical.is_loopback() {
            let bucket = guard.loopback.get_or_insert_with(|| {
                VerifyTokenBucket::new_at(
                    TX_VERIFY_LOOPBACK_BURST_UNITS,
                    TX_VERIFY_LOOPBACK_REFILL_PER_SEC,
                    TX_VERIFY_MAX_DEBT_UNITS,
                    now,
                )
            });
            return bucket.try_consume_at(cost, now);
        }

        if !guard.per_ip.contains_key(&canonical) && guard.per_ip.len() >= MAX_VERIFY_BUDGET_BUCKETS
        {
            // Evict buckets that have fully refilled (idle peers) first.
            guard.per_ip.retain(|_, bucket| {
                bucket.refill_at(now);
                bucket.tokens < bucket.burst
            });
            if guard.per_ip.len() >= MAX_VERIFY_BUDGET_BUCKETS {
                if let Some(victim) = guard
                    .per_ip
                    .iter()
                    .max_by(|(_, a), (_, b)| a.tokens.total_cmp(&b.tokens))
                    .map(|(&k, _)| k)
                {
                    guard.per_ip.remove(&victim);
                }
            }
        }

        let bucket = guard.per_ip.entry(canonical).or_insert_with(|| {
            VerifyTokenBucket::new_at(
                TX_VERIFY_BURST_UNITS,
                TX_VERIFY_REFILL_PER_SEC,
                TX_VERIFY_MAX_DEBT_UNITS,
                now,
            )
        });
        bucket.try_consume_at(cost, now)
    }
}

#[derive(Default)]
struct RecentRejectCache {
    set: HashSet<Hash256>,
    order: VecDeque<Hash256>,
    capacity: usize,
}

impl RecentRejectCache {
    fn new(capacity: usize) -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    fn effective_capacity(&self) -> usize {
        if self.capacity == 0 {
            MAX_RECENT_REJECTS
        } else {
            self.capacity
        }
    }

    fn contains(&self, txid: &Hash256) -> bool {
        self.set.contains(txid)
    }

    fn insert(&mut self, txid: Hash256) {
        if self.set.contains(&txid) {
            return;
        }
        let cap = self.effective_capacity();
        while self.order.len() >= cap {
            if let Some(oldest) = self.order.pop_front() {
                self.set.remove(&oldest);
            }
        }
        self.set.insert(txid);
        self.order.push_back(txid);
    }

    fn clear(&mut self) {
        self.set.clear();
        self.order.clear();
    }
}

const _: () = assert!(
    (STANDARD_SCRIPT_VERIFY_FLAGS & BLOCK_SCRIPT_VERIFY_FLAGS) == BLOCK_SCRIPT_VERIFY_FLAGS,
    "STANDARD_SCRIPT_VERIFY_FLAGS must be a superset of BLOCK_SCRIPT_VERIFY_FLAGS"
);

/// Returns the collateral `OutPoint` for a FluxNode START/CONFIRM transaction, or `None` for normal txs.
pub fn fluxnode_tx_collateral(tx: &Transaction) -> Option<&OutPoint> {
    match tx.fluxnode.as_ref()? {
        FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => Some(&start.collateral),
        FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm)) => Some(&confirm.collateral),
        FluxnodeTx::V6(FluxnodeTxV6::Start(start)) => match &start.variant {
            FluxnodeStartVariantV6::Normal { collateral, .. }
            | FluxnodeStartVariantV6::P2sh { collateral, .. } => Some(collateral),
        },
        FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm)) => Some(&confirm.collateral),
    }
}

/// Returns the `sig_time` for a FluxNode START/CONFIRM transaction, or `None` for normal txs.
pub fn fluxnode_tx_sig_time(tx: &Transaction) -> Option<u32> {
    match tx.fluxnode.as_ref()? {
        FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => Some(start.sig_time),
        FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm)) => Some(confirm.sig_time),
        FluxnodeTx::V6(FluxnodeTxV6::Start(start)) => match &start.variant {
            FluxnodeStartVariantV6::Normal { sig_time, .. }
            | FluxnodeStartVariantV6::P2sh { sig_time, .. } => Some(*sig_time),
        },
        FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm)) => Some(confirm.sig_time),
    }
}

/// Computes total consensus sigops (`legacy_sigops + p2sh_sigops`) for `tx` given each input's
/// `prevout.script_pubkey` (matching `connect_block` in `fluxd-chainstate`).
pub fn tx_total_sigops(tx: &Transaction, prev_scripts: &[Vec<u8>]) -> u32 {
    let mut sigops = 0u32;
    for input in &tx.vin {
        sigops = sigops.saturating_add(
            u32::try_from(script_sigop_count(&input.script_sig, false)).unwrap_or(u32::MAX),
        );
    }
    for output in &tx.vout {
        sigops = sigops.saturating_add(
            u32::try_from(script_sigop_count(&output.script_pubkey, false)).unwrap_or(u32::MAX),
        );
    }
    for (input, prev_script) in tx.vin.iter().zip(prev_scripts.iter()) {
        if is_p2sh(prev_script) {
            sigops = sigops.saturating_add(
                u32::try_from(p2sh_sigop_count(prev_script, &input.script_sig)).unwrap_or(u32::MAX),
            );
        }
    }
    sigops
}

fn tx_is_expired_at_height(tx: &Transaction, next_height: i32) -> bool {
    if tx.expiry_height == 0 || next_height < 0 {
        return false;
    }
    (next_height as u32) > tx.expiry_height
}

/// Returns `true` if `tx` directly signals opt-in Replace-By-Fee per BIP 125 (`nSequence < 0xfffffffe`).
pub fn signals_opt_in_rbf(tx: &Transaction) -> bool {
    tx.vin.iter().any(|input| input.sequence < 0xffff_fffe)
}

const MEMPOOL_HEIGHT: u32 = 0x7fff_ffff;
const MAX_PRIORITY: f64 = 1e16;

pub struct MempoolEntry {
    pub txid: Hash256,
    pub tx: Transaction,
    pub raw: Vec<u8>,
    pub time: u64,
    pub height: i32,
    pub fee: i64,
    pub value_in: i64,
    pub modified_size: usize,
    pub priority: f64,
    pub was_clear_at_entry: bool,
    pub fee_delta: i64,
    pub priority_delta: f64,
    pub spent_outpoints: Vec<OutPoint>,
    pub parents: Vec<Hash256>,
    pub sigops: u32,
}

/// Validation runs outside the pool lock. A completed reorg invalidates any
/// admission that was still checking inputs against the old chain.
pub struct ValidatedEntry {
    entry: MempoolEntry,
    started: Instant,
}

impl std::ops::Deref for ValidatedEntry {
    type Target = MempoolEntry;

    fn deref(&self) -> &Self::Target {
        &self.entry
    }
}

#[cfg(test)]
impl From<MempoolEntry> for ValidatedEntry {
    fn from(entry: MempoolEntry) -> Self {
        Self {
            entry,
            started: Instant::now(),
        }
    }
}

impl MempoolEntry {
    pub fn size(&self) -> usize {
        self.raw.len()
    }

    pub fn modified_fee(&self) -> i64 {
        self.fee.saturating_add(self.fee_delta)
    }

    pub fn starting_priority(&self) -> f64 {
        self.priority
    }

    pub fn modified_starting_priority(&self) -> f64 {
        self.priority + self.priority_delta
    }

    pub fn current_priority(&self, current_height: i32) -> f64 {
        if self.modified_size == 0 {
            return self.starting_priority();
        }
        let delta = current_height.saturating_sub(self.height).max(0) as f64;
        let value_in = self.value_in.max(0) as f64;
        let increased = delta * value_in / (self.modified_size as f64);
        (self.priority + increased).min(MAX_PRIORITY)
    }

    pub fn modified_current_priority(&self, current_height: i32) -> f64 {
        if self.modified_size == 0 {
            return self.modified_starting_priority();
        }
        let delta = current_height.saturating_sub(self.height).max(0) as f64;
        let value_in = self.value_in.max(0) as f64;
        let increased = delta * value_in / (self.modified_size as f64);
        (self.priority + increased + self.priority_delta).min(MAX_PRIORITY)
    }
}

#[derive(Clone, Debug)]
struct OrphanTx {
    txid: Hash256,
    raw: Vec<u8>,
    received: u64,
    missing_parents: Vec<Hash256>,
    limit_free: bool,
}

#[derive(Clone, Debug)]
pub struct MempoolPrevout {
    pub value: i64,
    pub script_pubkey: Vec<u8>,
}

#[derive(Default)]
pub struct Mempool {
    entries: HashMap<Hash256, MempoolEntry>,
    spent: HashMap<OutPoint, Hash256>,
    sprout_nullifiers: HashMap<Hash256, Hash256>,
    sapling_nullifiers: HashMap<Hash256, Hash256>,
    fluxnode_by_collateral: HashMap<OutPoint, Hash256>,
    scripthash_txs: HashMap<[u8; 32], HashSet<Hash256>>,
    tx_scripthashes: HashMap<Hash256, Vec<[u8; 32]>>,
    children: HashMap<Hash256, Vec<Hash256>>,
    prioritisations: HashMap<Hash256, Prioritisation>,
    orphans: HashMap<Hash256, OrphanTx>,
    orphans_by_parent: HashMap<Hash256, Vec<Hash256>>,
    recent_rejects: RecentRejectCache,
    orphan_bytes: usize,
    total_bytes: usize,
    max_bytes: usize,
    revision: u64,
    reconciling: bool,
    last_reorg: Option<Instant>,
}

#[derive(Default)]
pub struct BlockPurgeOutcome {
    pub mined: Vec<MempoolEntry>,
    pub conflicted: Vec<MempoolEntry>,
    pub expired: Vec<MempoolEntry>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Prioritisation {
    pub priority_delta: f64,
    pub fee_delta: i64,
}

impl Mempool {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            spent: HashMap::new(),
            sprout_nullifiers: HashMap::new(),
            sapling_nullifiers: HashMap::new(),
            fluxnode_by_collateral: HashMap::new(),
            scripthash_txs: HashMap::new(),
            tx_scripthashes: HashMap::new(),
            children: HashMap::new(),
            prioritisations: HashMap::new(),
            orphans: HashMap::new(),
            orphans_by_parent: HashMap::new(),
            recent_rejects: RecentRejectCache::new(MAX_RECENT_REJECTS),
            orphan_bytes: 0,
            total_bytes: 0,
            max_bytes,
            revision: 0,
            reconciling: false,
            last_reorg: None,
        }
    }

    #[allow(dead_code)]
    pub fn clear(&mut self) {
        self.entries.clear();
        self.spent.clear();
        self.sprout_nullifiers.clear();
        self.sapling_nullifiers.clear();
        self.fluxnode_by_collateral.clear();
        self.scripthash_txs.clear();
        self.tx_scripthashes.clear();
        self.children.clear();
        self.prioritisations.clear();
        self.orphans.clear();
        self.orphans_by_parent.clear();
        self.recent_rejects.clear();
        self.orphan_bytes = 0;
        self.total_bytes = 0;
        self.revision = self.revision.saturating_add(1);
    }

    pub fn is_recent_reject(&self, txid: &Hash256) -> bool {
        self.recent_rejects.contains(txid)
    }

    pub fn mark_recent_reject(&mut self, txid: Hash256) {
        self.recent_rejects.insert(txid);
    }

    #[allow(dead_code)]
    pub fn clear_recent_rejects(&mut self) {
        self.recent_rejects.clear();
    }

    /// Cheap pre-verification check executed under the mempool lock BEFORE running expensive
    /// script or Groth16 shielded proof verification. Rejects duplicate txids, non-replaceable
    /// FluxNode collateral conflicts, and non-replaceable transparent input / Sprout / Sapling
    /// nullifier conflicts in O(inputs + nullifiers).
    pub fn check_pre_verify_conflicts(
        &self,
        txid: &Hash256,
        tx: &Transaction,
        allow_rbf: bool,
    ) -> Result<(), MempoolError> {
        if self.entries.contains_key(txid) {
            return Err(MempoolError::new(
                MempoolErrorKind::AlreadyInMempool,
                "transaction already in mempool",
            ));
        }

        if let Some(collateral) = fluxnode_tx_collateral(tx) {
            if let Some(&existing_txid) = self.fluxnode_by_collateral.get(collateral) {
                if let Some(existing_entry) = self.entries.get(&existing_txid) {
                    let incoming_sig_time = fluxnode_tx_sig_time(tx).unwrap_or(0);
                    let existing_sig_time = fluxnode_tx_sig_time(&existing_entry.tx).unwrap_or(0);
                    if incoming_sig_time <= existing_sig_time {
                        return Err(MempoolError::new(
                            MempoolErrorKind::ConflictingInput,
                            "fluxnode-tx-outpoint-sigTime-older-cant-replace",
                        ));
                    }
                }
            }
        }

        let direct_conflicts = self.collect_conflicts(tx);
        if direct_conflicts.is_empty() {
            return Ok(());
        }

        if !allow_rbf {
            return Err(MempoolError::new(
                MempoolErrorKind::ConflictingInput,
                format!(
                    "transaction conflicts with mempool tx {}",
                    hash256_to_hex(&direct_conflicts[0])
                ),
            ));
        }

        for cid in &direct_conflicts {
            if !self.is_replaceable(cid) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    format!(
                        "conflicting tx {} does not signal BIP 125 RBF",
                        hash256_to_hex(cid)
                    ),
                ));
            }
        }

        let mut eviction_set: HashSet<Hash256> = HashSet::new();
        let mut stack: Vec<Hash256> = direct_conflicts;
        while let Some(cur) = stack.pop() {
            if !eviction_set.insert(cur) {
                continue;
            }
            if eviction_set.len() > BIP125_MAX_REPLACEMENT_CANDIDATES {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    "too many potential replacements (exceeds BIP 125 limit of 100)",
                ));
            }
            if let Some(children) = self.children.get(&cur) {
                for &child in children {
                    if !eviction_set.contains(&child) {
                        stack.push(child);
                    }
                }
            }
        }

        for input in &tx.vin {
            if eviction_set.contains(&input.prevout.hash) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    "replacement transaction spends an output of a transaction it replaces",
                ));
            }
        }

        Ok(())
    }

    /// Returns a snapshot of `(txid, raw)` in topological parent-before-child order
    /// (tie-broken by `(entry_time, txid)`), ensuring persisted mempools reload unconfirmed
    /// chains cleanly without dropping children whose txid sorts ahead of their parent.
    pub fn snapshot_topological(&self) -> Vec<(Hash256, Vec<u8>)> {
        self.map_topological(|entry| (entry.txid, entry.raw.clone()))
    }

    fn map_topological<T>(&self, mut map: impl FnMut(&MempoolEntry) -> T) -> Vec<T> {
        let mut in_degree: HashMap<Hash256, usize> = HashMap::with_capacity(self.entries.len());
        let mut ready: BinaryHeap<Reverse<(u64, Hash256)>> = BinaryHeap::new();

        for (&txid, entry) in &self.entries {
            let deg = entry
                .parents
                .iter()
                .filter(|parent| self.entries.contains_key(*parent))
                .count();
            in_degree.insert(txid, deg);
            if deg == 0 {
                ready.push(Reverse((entry.time, txid)));
            }
        }

        let mut out = Vec::with_capacity(self.entries.len());
        let mut emitted: HashSet<Hash256> = HashSet::with_capacity(self.entries.len());
        while let Some(Reverse((_, txid))) = ready.pop() {
            if !emitted.insert(txid) {
                continue;
            }
            if let Some(entry) = self.entries.get(&txid) {
                out.push(map(entry));
            }
            if let Some(children) = self.children.get(&txid) {
                for &child in children {
                    if let Some(deg) = in_degree.get_mut(&child) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            if let Some(child_entry) = self.entries.get(&child) {
                                ready.push(Reverse((child_entry.time, child)));
                            }
                        }
                    }
                }
            }
        }

        if out.len() < self.entries.len() {
            let mut remaining: Vec<(u64, Hash256)> = self
                .entries
                .iter()
                .filter(|(txid, _)| !emitted.contains(*txid))
                .map(|(&txid, entry)| (entry.time, txid))
                .collect();
            remaining.sort_unstable();
            for (_, txid) in remaining {
                if let Some(entry) = self.entries.get(&txid) {
                    out.push(map(entry));
                }
            }
        }

        out
    }

    #[allow(dead_code)]
    pub fn fluxnode_tx_for_collateral(&self, collateral: &OutPoint) -> Option<Hash256> {
        self.fluxnode_by_collateral.get(collateral).copied()
    }

    pub fn is_reconciling(&self) -> bool {
        self.reconciling
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn contains(&self, txid: &Hash256) -> bool {
        self.entries.contains_key(txid)
    }

    pub fn is_spent(&self, outpoint: &OutPoint) -> bool {
        self.spent.contains_key(outpoint)
    }

    #[cfg(any(feature = "operator", test))]
    pub fn spender(&self, outpoint: &OutPoint) -> Option<Hash256> {
        self.spent.get(outpoint).copied()
    }

    #[cfg(any(feature = "operator", test))]
    pub fn sprout_nullifier_spender(&self, nullifier: &Hash256) -> Option<Hash256> {
        self.sprout_nullifiers.get(nullifier).copied()
    }

    #[cfg(any(feature = "operator", test))]
    pub fn sapling_nullifier_spender(&self, nullifier: &Hash256) -> Option<Hash256> {
        self.sapling_nullifiers.get(nullifier).copied()
    }

    pub fn size(&self) -> usize {
        self.entries.len()
    }

    pub fn bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(feature = "operator")]
    pub fn usage(&self) -> usize {
        self.total_bytes
    }

    #[cfg(any(feature = "operator", test))]
    pub fn txids(&self) -> Vec<Hash256> {
        let mut out: Vec<_> = self.entries.keys().copied().collect();
        out.sort();
        out
    }

    pub fn get(&self, txid: &Hash256) -> Option<&MempoolEntry> {
        self.entries.get(txid)
    }

    pub fn prevout(&self, outpoint: &OutPoint) -> Option<MempoolPrevout> {
        let entry = self.entries.get(&outpoint.hash)?;
        let index = usize::try_from(outpoint.index).ok()?;
        let txout = entry.tx.vout.get(index)?;
        Some(MempoolPrevout {
            value: txout.value,
            script_pubkey: txout.script_pubkey.clone(),
        })
    }

    pub fn prevouts_for_tx(&self, tx: &Transaction) -> HashMap<OutPoint, MempoolPrevout> {
        let mut out = HashMap::new();
        for input in &tx.vin {
            if out.contains_key(&input.prevout) {
                continue;
            }
            if let Some(prevout) = self.prevout(&input.prevout) {
                out.insert(input.prevout.clone(), prevout);
            }
        }
        out
    }

    pub fn entries(&self) -> impl Iterator<Item = &MempoolEntry> {
        self.entries.values()
    }

    /// Returns the set of mempool txids touching `scripthash` in outputs or unconfirmed
    /// parent prevouts in O(1), avoiding full mempool scans under the global mutex.
    #[cfg(any(feature = "operator", test))]
    pub fn txids_for_scripthash(&self, scripthash: &[u8; 32]) -> Option<&HashSet<Hash256>> {
        self.scripthash_txs.get(scripthash)
    }

    /// Returns the indexed Electrum scripthashes touched by `txid` (outputs and unconfirmed
    /// mempool parent prevouts).
    #[cfg(any(feature = "operator", test))]
    pub fn scripthashes_for_tx(&self, txid: &Hash256) -> Option<&[[u8; 32]]> {
        self.tx_scripthashes.get(txid).map(Vec::as_slice)
    }

    fn index_entry_scripthashes(&mut self, entry: &MempoolEntry) {
        let mut touched: HashSet<[u8; 32]> = HashSet::new();
        for output in &entry.tx.vout {
            touched.insert(fluxd_primitives::hash::scripthash_from_script_pubkey(
                &output.script_pubkey,
            ));
        }
        for input in &entry.tx.vin {
            if let Some(prev) = self.prevout(&input.prevout) {
                touched.insert(fluxd_primitives::hash::scripthash_from_script_pubkey(
                    &prev.script_pubkey,
                ));
            }
        }
        if touched.is_empty() {
            return;
        }
        let mut list = Vec::with_capacity(touched.len());
        for sh in touched {
            self.scripthash_txs
                .entry(sh)
                .or_default()
                .insert(entry.txid);
            list.push(sh);
        }
        self.tx_scripthashes.insert(entry.txid, list);
    }

    fn unindex_entry_scripthashes(&mut self, txid: &Hash256) {
        let Some(touched) = self.tx_scripthashes.remove(txid) else {
            return;
        };
        for sh in touched {
            let empty = match self.scripthash_txs.get_mut(&sh) {
                Some(set) => {
                    set.remove(txid);
                    set.is_empty()
                }
                None => false,
            };
            if empty {
                self.scripthash_txs.remove(&sh);
            }
        }
    }

    #[cfg(any(feature = "operator", test))]
    pub fn orphan_count(&self) -> usize {
        self.orphans.len()
    }

    #[cfg(feature = "operator")]
    pub fn orphan_bytes(&self) -> usize {
        self.orphan_bytes
    }

    pub fn has_orphan(&self, txid: &Hash256) -> bool {
        self.orphans.contains_key(txid)
    }

    pub fn store_orphan(
        &mut self,
        txid: Hash256,
        raw: Vec<u8>,
        missing_inputs: Vec<OutPoint>,
        limit_free: bool,
    ) {
        let missing_parents = orphan_parent_txids(&missing_inputs);
        if missing_parents.is_empty() {
            return;
        }
        self.insert_orphan(OrphanTx {
            txid,
            raw,
            received: now_secs(),
            missing_parents,
            limit_free,
        });
    }

    fn take_orphans_for_parent(&mut self, parent_txid: &Hash256) -> Vec<OrphanTx> {
        let Some(txids) = self.orphans_by_parent.remove(parent_txid) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for txid in txids {
            if let Some(orphan) = self.remove_orphan(&txid) {
                out.push(orphan);
            }
        }
        out
    }

    fn insert_orphan(&mut self, orphan: OrphanTx) {
        self.prune_orphans();

        if DEFAULT_MAX_ORPHANS == 0 || DEFAULT_MAX_ORPHAN_BYTES == 0 {
            return;
        }

        if orphan.raw.len() > MAX_ORPHAN_TX_BYTES || orphan.raw.len() > DEFAULT_MAX_ORPHAN_BYTES {
            return;
        }

        if self.orphans.contains_key(&orphan.txid) {
            self.remove_orphan(&orphan.txid);
        }

        while self.orphans.len() >= DEFAULT_MAX_ORPHANS
            || self.orphan_bytes.saturating_add(orphan.raw.len()) > DEFAULT_MAX_ORPHAN_BYTES
        {
            if !self.evict_oldest_orphan() {
                break;
            }
        }

        self.orphan_bytes = self.orphan_bytes.saturating_add(orphan.raw.len());
        for parent in &orphan.missing_parents {
            let children = self.orphans_by_parent.entry(*parent).or_default();
            if !children.contains(&orphan.txid) {
                children.push(orphan.txid);
            }
        }
        self.orphans.insert(orphan.txid, orphan);
    }

    fn evict_oldest_orphan(&mut self) -> bool {
        let Some(oldest_txid) = self
            .orphans
            .values()
            .min_by_key(|orphan| orphan.received)
            .map(|orphan| orphan.txid)
        else {
            return false;
        };
        self.remove_orphan(&oldest_txid);
        true
    }

    fn prune_orphans(&mut self) {
        if DEFAULT_ORPHAN_TTL_SECS == 0 {
            return;
        }
        let cutoff = now_secs().saturating_sub(DEFAULT_ORPHAN_TTL_SECS);
        let stale: Vec<Hash256> = self
            .orphans
            .iter()
            .filter_map(|(txid, orphan)| {
                if orphan.received <= cutoff {
                    Some(*txid)
                } else {
                    None
                }
            })
            .collect();
        for txid in stale {
            self.remove_orphan(&txid);
        }
    }

    fn remove_orphan(&mut self, txid: &Hash256) -> Option<OrphanTx> {
        let orphan = self.orphans.remove(txid)?;
        self.orphan_bytes = self.orphan_bytes.saturating_sub(orphan.raw.len());

        let mut empty_parents = Vec::new();
        for parent in &orphan.missing_parents {
            if let Some(children) = self.orphans_by_parent.get_mut(parent) {
                children.retain(|child| child != txid);
                if children.is_empty() {
                    empty_parents.push(*parent);
                }
            }
        }
        for parent in empty_parents {
            self.orphans_by_parent.remove(&parent);
        }

        Some(orphan)
    }

    pub fn prioritise_transaction(&mut self, txid: Hash256, priority_delta: f64, fee_delta: i64) {
        let entry = self.prioritisations.entry(txid).or_default();
        entry.priority_delta += priority_delta;
        entry.fee_delta = entry.fee_delta.saturating_add(fee_delta);

        if let Some(tx) = self.entries.get_mut(&txid) {
            tx.priority_delta += priority_delta;
            tx.fee_delta = tx.fee_delta.saturating_add(fee_delta);
        }
        self.revision = self.revision.saturating_add(1);
    }

    fn check_package_limits(&self, entry: &MempoolEntry) -> Result<(), MempoolError> {
        let mut ancestors: HashSet<Hash256> = HashSet::new();
        let mut stack: Vec<Hash256> = entry
            .parents
            .iter()
            .copied()
            .filter(|parent| self.entries.contains_key(parent))
            .collect();

        let mut ancestor_bytes = entry.size();
        while let Some(cur) = stack.pop() {
            if !ancestors.insert(cur) {
                continue;
            }
            let Some(anc_entry) = self.entries.get(&cur) else {
                continue;
            };
            ancestor_bytes = ancestor_bytes.saturating_add(anc_entry.size());
            if ancestors.len().saturating_add(1) > MAX_MEMPOOL_ANCESTORS {
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidTransaction,
                    format!(
                        "too-long-mempool-chain: ancestor count {} exceeds limit {}",
                        ancestors.len().saturating_add(1),
                        MAX_MEMPOOL_ANCESTORS
                    ),
                ));
            }
            if ancestor_bytes > MAX_ANCESTOR_PACKAGE_BYTES {
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidTransaction,
                    format!(
                        "too-long-mempool-chain: ancestor package size {} exceeds limit {}",
                        ancestor_bytes, MAX_ANCESTOR_PACKAGE_BYTES
                    ),
                ));
            }
            for &parent in &anc_entry.parents {
                if !ancestors.contains(&parent) && self.entries.contains_key(&parent) {
                    stack.push(parent);
                }
            }
        }

        if ancestors.is_empty() {
            return Ok(());
        }

        for &anc_txid in &ancestors {
            let mut descendants: HashSet<Hash256> = HashSet::new();
            let mut desc_stack: Vec<Hash256> = vec![anc_txid];
            let mut descendant_bytes = entry.size();
            while let Some(cur) = desc_stack.pop() {
                if !descendants.insert(cur) {
                    continue;
                }
                if let Some(desc_entry) = self.entries.get(&cur) {
                    descendant_bytes = descendant_bytes.saturating_add(desc_entry.size());
                }
                if descendants.len().saturating_add(1) > MAX_MEMPOOL_DESCENDANTS {
                    return Err(MempoolError::new(
                        MempoolErrorKind::InvalidTransaction,
                        format!(
                            "too-long-mempool-chain: descendant count {} exceeds limit {}",
                            descendants.len().saturating_add(1),
                            MAX_MEMPOOL_DESCENDANTS
                        ),
                    ));
                }
                if descendant_bytes > MAX_DESCENDANT_PACKAGE_BYTES {
                    return Err(MempoolError::new(
                        MempoolErrorKind::InvalidTransaction,
                        format!(
                            "too-long-mempool-chain: descendant package size {} exceeds limit {}",
                            descendant_bytes, MAX_DESCENDANT_PACKAGE_BYTES
                        ),
                    ));
                }
                if let Some(children) = self.children.get(&cur) {
                    for &child in children {
                        if !descendants.contains(&child) && self.entries.contains_key(&child) {
                            desc_stack.push(child);
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn checked_entry(&self, validated: ValidatedEntry) -> Result<MempoolEntry, MempoolError> {
        if self.reconciling
            || self.last_reorg.is_some_and(|end| {
                validated.started <= end || validated.parents.iter().any(|id| !self.contains(id))
            })
        {
            return Err(MempoolError::new(
                MempoolErrorKind::Internal,
                "chain reorganized during transaction validation, retry",
            ));
        }
        Ok(validated.entry)
    }

    pub fn insert(
        &mut self,
        entry: impl Into<ValidatedEntry>,
    ) -> Result<MempoolInsertOutcome, MempoolError> {
        let entry = self.checked_entry(entry.into())?;
        self.insert_inner(entry, true)
    }

    fn insert_inner(
        &mut self,
        mut entry: MempoolEntry,
        notify: bool,
    ) -> Result<MempoolInsertOutcome, MempoolError> {
        if let Some(priority) = self.prioritisations.get(&entry.txid) {
            entry.priority_delta += priority.priority_delta;
            entry.fee_delta = entry.fee_delta.saturating_add(priority.fee_delta);
        }

        let inserted_txid = entry.txid;
        let parents = entry.parents.clone();
        if self.max_bytes > 0 && entry.size() > self.max_bytes {
            return Err(MempoolError::new(
                MempoolErrorKind::MempoolFull,
                "transaction too large for mempool",
            ));
        }
        if self.entries.contains_key(&entry.txid) {
            return Err(MempoolError::new(
                MempoolErrorKind::AlreadyInMempool,
                "transaction already in mempool",
            ));
        }
        let fluxnode_collateral = fluxnode_tx_collateral(&entry.tx).cloned();
        let mut replaced_fluxnode_txid: Option<Hash256> = None;
        if let Some(ref collateral) = fluxnode_collateral {
            if let Some(&existing_txid) = self.fluxnode_by_collateral.get(collateral) {
                if let Some(existing_entry) = self.entries.get(&existing_txid) {
                    let incoming_sig_time = fluxnode_tx_sig_time(&entry.tx).unwrap_or(0);
                    let existing_sig_time = fluxnode_tx_sig_time(&existing_entry.tx).unwrap_or(0);
                    if incoming_sig_time > existing_sig_time {
                        replaced_fluxnode_txid = Some(existing_txid);
                    } else {
                        return Err(MempoolError::new(
                            MempoolErrorKind::ConflictingInput,
                            "fluxnode-tx-outpoint-sigTime-older-cant-replace",
                        ));
                    }
                }
            }
        }
        for outpoint in &entry.spent_outpoints {
            if let Some(conflict) = self.spent.get(outpoint) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    format!(
                        "input {}:{} already spent by {}",
                        hash256_to_hex(&outpoint.hash),
                        outpoint.index,
                        hash256_to_hex(conflict)
                    ),
                ));
            }
        }
        for joinsplit in &entry.tx.join_splits {
            for nullifier in &joinsplit.nullifiers {
                if let Some(conflict) = self.sprout_nullifiers.get(nullifier) {
                    return Err(MempoolError::new(
                        MempoolErrorKind::ConflictingInput,
                        format!(
                            "sprout nullifier {} already spent by {}",
                            hash256_to_hex(nullifier),
                            hash256_to_hex(conflict)
                        ),
                    ));
                }
            }
        }
        for spend in &entry.tx.shielded_spends {
            if let Some(conflict) = self.sapling_nullifiers.get(&spend.nullifier) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    format!(
                        "sapling nullifier {} already spent by {}",
                        hash256_to_hex(&spend.nullifier),
                        hash256_to_hex(conflict)
                    ),
                ));
            }
        }
        self.check_package_limits(&entry)?;
        let mut excluded: HashSet<Hash256> = HashSet::new();
        if let Some(old_txid) = replaced_fluxnode_txid {
            excluded.insert(old_txid);
        }
        if self.max_bytes > 0
            && !self.can_fit_with_eviction(&entry, entry.modified_fee(), &excluded)
        {
            return Err(MempoolError::new(
                MempoolErrorKind::MempoolFull,
                "mempool full",
            ));
        }

        let mut outcome = MempoolInsertOutcome::default();
        if let Some(old_txid) = replaced_fluxnode_txid {
            let removed = self.remove_with_descendants(&old_txid);
            for rem in removed {
                outcome.evicted = outcome.evicted.saturating_add(1);
                outcome.evicted_bytes = outcome.evicted_bytes.saturating_add(rem.size() as u64);
                outcome.evicted_txids.push(rem.txid);
            }
        }

        for outpoint in &entry.spent_outpoints {
            self.spent.insert(outpoint.clone(), entry.txid);
        }
        for joinsplit in &entry.tx.join_splits {
            for nullifier in &joinsplit.nullifiers {
                self.sprout_nullifiers.insert(*nullifier, entry.txid);
            }
        }
        for spend in &entry.tx.shielded_spends {
            self.sapling_nullifiers.insert(spend.nullifier, entry.txid);
        }
        if let Some(collateral) = fluxnode_collateral {
            self.fluxnode_by_collateral.insert(collateral, entry.txid);
        }
        self.index_entry_scripthashes(&entry);
        self.total_bytes = self.total_bytes.saturating_add(entry.raw.len());
        self.entries.insert(entry.txid, entry);
        for parent in parents {
            let children = self.children.entry(parent).or_default();
            if !children.contains(&inserted_txid) {
                children.push(inserted_txid);
            }
        }
        self.revision = self.revision.saturating_add(1);

        if self.max_bytes > 0 && self.total_bytes > self.max_bytes {
            let extra = self.evict_to_fit();
            outcome.evicted = outcome.evicted.saturating_add(extra.evicted);
            outcome.evicted_bytes = outcome.evicted_bytes.saturating_add(extra.evicted_bytes);
            outcome.evicted_txids.extend(extra.evicted_txids);
        }

        if self.max_bytes > 0 && !self.entries.contains_key(&inserted_txid) {
            return Err(MempoolError::new(
                MempoolErrorKind::MempoolFull,
                "mempool full",
            ));
        }

        if notify {
            if let Some(zmq) = crate::zmq_publisher() {
                if let Some(inserted) = self.entries.get(&inserted_txid) {
                    zmq.notify_tx(&inserted_txid, Some(inserted.raw.as_slice()));
                }
            }
        }

        Ok(outcome)
    }

    /// Collects all direct conflicting mempool txids for `tx` across transparent inputs
    /// and Sprout/Sapling nullifiers.
    pub fn collect_conflicts(&self, tx: &Transaction) -> Vec<Hash256> {
        let mut seen: HashSet<Hash256> = HashSet::new();
        let mut conflicts = Vec::new();
        for input in &tx.vin {
            if let Some(conflict) = self.spent.get(&input.prevout) {
                if seen.insert(*conflict) {
                    conflicts.push(*conflict);
                }
            }
        }
        for joinsplit in &tx.join_splits {
            for nullifier in &joinsplit.nullifiers {
                if let Some(conflict) = self.sprout_nullifiers.get(nullifier) {
                    if seen.insert(*conflict) {
                        conflicts.push(*conflict);
                    }
                }
            }
        }
        for spend in &tx.shielded_spends {
            if let Some(conflict) = self.sapling_nullifiers.get(&spend.nullifier) {
                if seen.insert(*conflict) {
                    conflicts.push(*conflict);
                }
            }
        }
        conflicts
    }

    /// Returns `true` if `txid` signals BIP 125 opt-in RBF directly or inherits it from
    /// any unconfirmed mempool ancestor.
    pub fn is_replaceable(&self, txid: &Hash256) -> bool {
        let mut visited: HashSet<Hash256> = HashSet::new();
        let mut stack: Vec<Hash256> = vec![*txid];
        while let Some(cur) = stack.pop() {
            if !visited.insert(cur) {
                continue;
            }
            let Some(entry) = self.entries.get(&cur) else {
                continue;
            };
            if signals_opt_in_rbf(&entry.tx) {
                return true;
            }
            for parent in &entry.parents {
                if !visited.contains(parent) {
                    stack.push(*parent);
                }
            }
        }
        false
    }

    /// Returns `true` iff `tx` has at least one mempool conflict AND every direct conflict
    /// signals BIP 125 opt-in RBF (directly or via an unconfirmed ancestor).
    #[cfg(any(feature = "operator", test))]
    pub fn can_replace_conflicts(&self, tx: &Transaction) -> bool {
        let conflicts = self.collect_conflicts(tx);
        !conflicts.is_empty() && conflicts.iter().all(|cid| self.is_replaceable(cid))
    }

    #[cfg(any(feature = "operator", test))]
    fn restore_entry_directly(&mut self, entry: MempoolEntry) {
        let txid = entry.txid;
        for outpoint in &entry.spent_outpoints {
            self.spent.insert(outpoint.clone(), txid);
        }
        for joinsplit in &entry.tx.join_splits {
            for nullifier in &joinsplit.nullifiers {
                self.sprout_nullifiers.insert(*nullifier, txid);
            }
        }
        for spend in &entry.tx.shielded_spends {
            self.sapling_nullifiers.insert(spend.nullifier, txid);
        }
        if let Some(collateral) = fluxnode_tx_collateral(&entry.tx) {
            self.fluxnode_by_collateral.insert(collateral.clone(), txid);
        }
        self.index_entry_scripthashes(&entry);
        for &parent in &entry.parents {
            let children = self.children.entry(parent).or_default();
            if !children.contains(&txid) {
                children.push(txid);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(entry.raw.len());
        self.entries.insert(txid, entry);
    }

    fn can_fit_with_eviction(
        &self,
        entry: &MempoolEntry,
        entry_modified_fee: i64,
        excluded: &HashSet<Hash256>,
    ) -> bool {
        if self.max_bytes == 0 {
            return true;
        }
        if entry.size() > self.max_bytes {
            return false;
        }
        let excluded_bytes: usize = excluded
            .iter()
            .filter_map(|txid| self.entries.get(txid))
            .map(|e| e.size())
            .sum();
        let mut sim_bytes = self
            .total_bytes
            .saturating_sub(excluded_bytes)
            .saturating_add(entry.size());
        if sim_bytes <= self.max_bytes {
            return true;
        }

        let entry_candidate = EvictCandidate {
            txid: entry.txid,
            fee: entry_modified_fee,
            size: entry.size().max(1),
            time: entry.time,
        };

        // Only entries that sort strictly ahead of `entry` can be evicted before `entry` itself.
        // Filtering before sorting avoids O(N log N) work completely when `entry` is below the
        // mempool floor, and shrinks the sort to only worse-feerate entries otherwise.
        let mut candidates: Vec<EvictCandidate> = self
            .entries
            .values()
            .filter(|e| !excluded.contains(&e.txid))
            .filter_map(|e| {
                let cand = EvictCandidate {
                    txid: e.txid,
                    fee: e.modified_fee(),
                    size: e.size().max(1),
                    time: e.time,
                };
                (cmp_evict_candidate(&cand, &entry_candidate) == std::cmp::Ordering::Less)
                    .then_some(cand)
            })
            .collect();
        if candidates.is_empty() {
            return false;
        }
        candidates.sort_by(cmp_evict_candidate);

        let mut sim_removed: HashSet<Hash256> = HashSet::new();
        for candidate in candidates {
            if sim_bytes <= self.max_bytes {
                break;
            }
            if sim_removed.contains(&candidate.txid) {
                continue;
            }
            let mut stack = vec![candidate.txid];
            while let Some(cur) = stack.pop() {
                if cur == entry.txid {
                    return false;
                }
                if excluded.contains(&cur) || !sim_removed.insert(cur) {
                    continue;
                }
                if let Some(existing) = self.entries.get(&cur) {
                    sim_bytes = sim_bytes.saturating_sub(existing.size());
                }
                if let Some(children) = self.children.get(&cur) {
                    for &child in children {
                        if !excluded.contains(&child) && !sim_removed.contains(&child) {
                            stack.push(child);
                        }
                    }
                }
                if entry.parents.contains(&cur) {
                    return false;
                }
            }
        }

        sim_bytes <= self.max_bytes
    }

    /// Inserts `entry`, performing BIP 125 opt-in Replace-By-Fee if all conflicting
    /// mempool transactions signal replaceability and the fee/feerate/eviction rules pass.
    #[cfg(any(feature = "operator", test))]
    pub fn insert_with_rbf(
        &mut self,
        entry: impl Into<ValidatedEntry>,
        min_incremental_fee: i64,
    ) -> Result<MempoolInsertOutcome, MempoolError> {
        let entry = self.checked_entry(entry.into())?;
        if self.entries.contains_key(&entry.txid) {
            return Err(MempoolError::new(
                MempoolErrorKind::AlreadyInMempool,
                "transaction already in mempool",
            ));
        }

        if self.max_bytes > 0 && entry.size() > self.max_bytes {
            return Err(MempoolError::new(
                MempoolErrorKind::MempoolFull,
                "transaction too large for mempool",
            ));
        }

        let direct_conflicts = self.collect_conflicts(&entry.tx);
        if direct_conflicts.is_empty() {
            return self.insert_inner(entry, true);
        }

        // Rule 1 (BIP 125): every direct conflict must signal opt-in RBF (or inherit it).
        for cid in &direct_conflicts {
            if !self.is_replaceable(cid) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    format!(
                        "conflicting tx {} does not signal BIP 125 RBF",
                        hash256_to_hex(cid)
                    ),
                ));
            }
        }

        // Collect complete eviction set (all direct conflicts + all their descendants).
        let mut eviction_set: HashSet<Hash256> = HashSet::new();
        let mut stack: Vec<Hash256> = direct_conflicts.clone();
        while let Some(cur) = stack.pop() {
            if !eviction_set.insert(cur) {
                continue;
            }
            if eviction_set.len() > BIP125_MAX_REPLACEMENT_CANDIDATES {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    "too many potential replacements (exceeds BIP 125 limit of 100)",
                ));
            }
            if let Some(children) = self.children.get(&cur) {
                for child in children {
                    if !eviction_set.contains(child) {
                        stack.push(*child);
                    }
                }
            }
        }

        // Reject if the replacement itself spends an output from a transaction being evicted.
        for parent in &entry.parents {
            if eviction_set.contains(parent) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    "replacement transaction spends an output of a transaction it replaces",
                ));
            }
        }
        for outpoint in &entry.spent_outpoints {
            if eviction_set.contains(&outpoint.hash) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    "replacement transaction spends an output of a transaction it replaces",
                ));
            }
        }

        // Rule 3 & 4 (BIP 125): strictly higher total fee than all evicted txs + incremental relay fee.
        let mut evicted_fees: i64 = 0;
        let mut evicted_bytes: usize = 0;
        for cid in &eviction_set {
            if let Some(evicted) = self.entries.get(cid) {
                evicted_fees = evicted_fees.saturating_add(evicted.modified_fee());
                evicted_bytes = evicted_bytes.saturating_add(evicted.size());
            }
        }
        let required_fee = evicted_fees.saturating_add(min_incremental_fee.max(1));
        if entry.fee < required_fee {
            return Err(MempoolError::new(
                MempoolErrorKind::InsufficientFee,
                format!(
                    "insufficient RBF fee: {} < required {} (evicted fees {} + incremental {})",
                    entry.fee,
                    required_fee,
                    evicted_fees,
                    min_incremental_fee.max(1)
                ),
            ));
        }

        // Rule 6: replacement feerate must strictly exceed every direct conflict's feerate.
        let rep_size = entry.size().max(1) as i128;
        let rep_fee = entry.fee as i128;
        for cid in &direct_conflicts {
            if let Some(conflict) = self.entries.get(cid) {
                let conf_size = conflict.size().max(1) as i128;
                let conf_fee = conflict.modified_fee() as i128;
                if rep_fee.saturating_mul(conf_size) <= conf_fee.saturating_mul(rep_size) {
                    return Err(MempoolError::new(
                        MempoolErrorKind::InsufficientFee,
                        "replacement feerate does not strictly exceed conflicting transaction feerate",
                    ));
                }
            }
        }

        // Check capacity before mutating anything so a failed RBF cannot evict
        // unrelated mempool transactions or disturb existing entries.
        let entry_modified_fee = entry.modified_fee().saturating_add(
            self.prioritisations
                .get(&entry.txid)
                .map_or(0, |p| p.fee_delta),
        );
        if self.max_bytes > 0
            && !self.can_fit_with_eviction(&entry, entry_modified_fee, &eviction_set)
        {
            return Err(MempoolError::new(
                MempoolErrorKind::MempoolFull,
                "mempool full",
            ));
        }

        // Commit replacement: remove all conflicting entries + descendants, then insert `entry`.
        // Keep the removed entries so we can restore them directly without re-applying
        // prioritisation deltas or re-emitting ZMQ notifications if `self.insert_inner(entry, true)` fails.
        let orig_revision = self.revision;
        let mut removed_entries: Vec<MempoolEntry> = Vec::with_capacity(eviction_set.len());
        let mut replaced_txids: Vec<Hash256> = Vec::with_capacity(eviction_set.len());
        let mut replaced_count = 0usize;
        let mut replaced_bytes = 0usize;
        for cid in direct_conflicts {
            let removed = self.remove_with_descendants(&cid);
            for rem in removed {
                replaced_count += 1;
                replaced_bytes = replaced_bytes.saturating_add(rem.size());
                replaced_txids.push(rem.txid);
                removed_entries.push(rem);
            }
        }

        let mut outcome = match self.insert_inner(entry, true) {
            Ok(outcome) => outcome,
            Err(err) => {
                // `remove_with_descendants` collects in post-order (children first, parents last),
                // so reversing restores parents before children directly into internal maps
                // without re-applying `fee_delta`/`priority_delta` or re-emitting ZMQ events.
                for prev in removed_entries.into_iter().rev() {
                    self.restore_entry_directly(prev);
                }
                self.revision = orig_revision;
                return Err(err);
            }
        };
        outcome.evicted = outcome.evicted.saturating_add(replaced_count as u64);
        outcome.evicted_bytes = outcome.evicted_bytes.saturating_add(replaced_bytes as u64);
        outcome.evicted_txids.extend(replaced_txids);
        let _ = evicted_bytes;
        Ok(outcome)
    }

    #[allow(dead_code)]
    pub fn remove(&mut self, txid: &Hash256) -> Option<MempoolEntry> {
        let entry = self.entries.remove(txid)?;
        self.total_bytes = self.total_bytes.saturating_sub(entry.raw.len());
        self.unindex_entry_scripthashes(txid);
        for outpoint in &entry.spent_outpoints {
            if self.spent.get(outpoint) == Some(txid) {
                self.spent.remove(outpoint);
            }
        }
        for joinsplit in &entry.tx.join_splits {
            for nullifier in &joinsplit.nullifiers {
                if self.sprout_nullifiers.get(nullifier) == Some(txid) {
                    self.sprout_nullifiers.remove(nullifier);
                }
            }
        }
        for spend in &entry.tx.shielded_spends {
            if self.sapling_nullifiers.get(&spend.nullifier) == Some(txid) {
                self.sapling_nullifiers.remove(&spend.nullifier);
            }
        }
        if let Some(collateral) = fluxnode_tx_collateral(&entry.tx) {
            if self.fluxnode_by_collateral.get(collateral) == Some(txid) {
                self.fluxnode_by_collateral.remove(collateral);
            }
        }
        for parent in &entry.parents {
            let should_remove_parent = match self.children.get_mut(parent) {
                Some(children) => {
                    children.retain(|child| child != txid);
                    children.is_empty()
                }
                None => false,
            };
            if should_remove_parent {
                self.children.remove(parent);
            }
        }
        if let Some(children) = self.children.remove(txid) {
            for child in children {
                if let Some(child_entry) = self.entries.get_mut(&child) {
                    child_entry.parents.retain(|parent| parent != txid);
                }
            }
        }
        self.recent_rejects.clear();
        self.revision = self.revision.saturating_add(1);
        Some(entry)
    }

    pub fn remove_with_descendants(&mut self, txid: &Hash256) -> Vec<MempoolEntry> {
        // Iterative post-order DFS so arbitrarily deep unconfirmed chains cannot overflow the stack.
        let mut visited: HashSet<Hash256> = HashSet::new();
        let mut order: Vec<Hash256> = Vec::new();
        let mut stack: Vec<(Hash256, bool)> = vec![(*txid, false)];

        while let Some((current, expanded)) = stack.pop() {
            if expanded {
                order.push(current);
                continue;
            }
            if !visited.insert(current) {
                continue;
            }
            stack.push((current, true));
            if let Some(children) = self.children.get(&current) {
                for child in children {
                    if !visited.contains(child) {
                        stack.push((*child, false));
                    }
                }
            }
        }

        let mut removed = Vec::with_capacity(order.len());
        for txid in order {
            if let Some(entry) = self.remove(&txid) {
                removed.push(entry);
            }
        }
        removed
    }

    /// Removes all mempool transactions expired at `next_height`
    /// (`expiry_height > 0 && next_height > expiry_height`) together with their descendants.
    pub fn remove_expired(&mut self, next_height: i32) -> Vec<MempoolEntry> {
        let expired_ids: Vec<Hash256> = self
            .entries
            .iter()
            .filter_map(|(txid, entry)| {
                if tx_is_expired_at_height(&entry.tx, next_height) {
                    Some(*txid)
                } else {
                    None
                }
            })
            .collect();

        let mut removed = Vec::new();
        for txid in expired_ids {
            let entries = self.remove_with_descendants(&txid);
            for entry in entries {
                self.prioritisations.remove(&entry.txid);
                removed.push(entry);
            }
        }
        removed
    }

    /// Purges mined transactions, conflicting transactions (transparent `vin` outpoints, Sprout
    /// JoinSplit nullifiers, Sapling spend nullifiers, FluxNode collateral outpoints, and any
    /// FluxNode tx whose collateral was spent by a mined transparent input) with their descendants,
    /// plus transactions expired at `next_height` (with their descendants).
    pub fn purge_for_block(
        &mut self,
        block: &Block,
        txids: Option<&[Hash256]>,
        next_height: i32,
    ) -> BlockPurgeOutcome {
        let mut outcome = BlockPurgeOutcome::default();

        // 1. Remove mined transactions first (detaching unconfirmed children rather than dropping them).
        let mut mined_ids = Vec::with_capacity(block.transactions.len());
        for (idx, tx) in block.transactions.iter().enumerate() {
            let txid = txids
                .and_then(|cached| cached.get(idx).copied())
                .or_else(|| tx.txid().ok());
            if let Some(txid) = txid {
                mined_ids.push(txid);
            }
        }
        for txid in mined_ids {
            if let Some(entry) = self.remove(&txid) {
                self.prioritisations.remove(&entry.txid);
                outcome.mined.push(entry);
            }
        }

        // 2. Collect all remaining conflicting transactions across transparent inputs,
        //    Sprout/Sapling nullifiers, and FluxNode collateral outpoints.
        let mut conflicts: HashSet<Hash256> = HashSet::new();
        for tx in &block.transactions {
            for input in &tx.vin {
                if let Some(&cid) = self.spent.get(&input.prevout) {
                    conflicts.insert(cid);
                }
                if let Some(&cid) = self.fluxnode_by_collateral.get(&input.prevout) {
                    conflicts.insert(cid);
                }
            }
            for joinsplit in &tx.join_splits {
                for nullifier in &joinsplit.nullifiers {
                    if let Some(&cid) = self.sprout_nullifiers.get(nullifier) {
                        conflicts.insert(cid);
                    }
                }
            }
            for spend in &tx.shielded_spends {
                if let Some(&cid) = self.sapling_nullifiers.get(&spend.nullifier) {
                    conflicts.insert(cid);
                }
            }
            if let Some(collateral) = fluxnode_tx_collateral(tx) {
                if let Some(&cid) = self.fluxnode_by_collateral.get(collateral) {
                    conflicts.insert(cid);
                }
            }
        }

        for cid in conflicts {
            let entries = self.remove_with_descendants(&cid);
            for entry in entries {
                self.prioritisations.remove(&entry.txid);
                outcome.conflicted.push(entry);
            }
        }

        // 3. Always purge transactions expired at `next_height`, even on coinbase-only blocks.
        outcome.expired = self.remove_expired(next_height);
        self.recent_rejects.clear();

        outcome
    }

    /// Purges mined transactions, input/nullifier/FluxNode-collateral conflicts (and descendants),
    /// and expired transactions at `next_height` (and descendants). Returns total entries removed.
    #[allow(dead_code)]
    pub fn remove_conflicts_for_block(&mut self, block: &Block, next_height: i32) -> usize {
        let outcome = self.purge_for_block(block, None, next_height);
        outcome.mined.len() + outcome.conflicted.len() + outcome.expired.len()
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn evict_to_fit(&mut self) -> MempoolInsertOutcome {
        const FAST_PATH_EVICTIONS: usize = 4;
        let max_bytes = self.max_bytes;
        let mut evicted = 0u64;
        let mut evicted_bytes = 0u64;
        let mut evicted_txids: Vec<Hash256> = Vec::new();

        // Fast path: most inserts over `max_bytes` only need 1-4 evictions, which we can pick
        // via O(N) min-scans without allocating and sorting the entire mempool under lock.
        for _ in 0..FAST_PATH_EVICTIONS {
            if self.total_bytes <= max_bytes {
                return MempoolInsertOutcome {
                    evicted,
                    evicted_bytes,
                    evicted_txids,
                };
            }
            let Some(victim_txid) = self
                .entries
                .values()
                .map(|entry| EvictCandidate {
                    txid: entry.txid,
                    fee: entry.modified_fee(),
                    size: entry.size().max(1),
                    time: entry.time,
                })
                .min_by(cmp_evict_candidate)
                .map(|cand| cand.txid)
            else {
                break;
            };
            let removed = self.remove_with_descendants(&victim_txid);
            if removed.is_empty() {
                break;
            }
            evicted_txids.extend(removed.iter().map(|entry| entry.txid));
            evicted = evicted.saturating_add(removed.len() as u64);
            evicted_bytes = evicted_bytes.saturating_add(
                removed
                    .iter()
                    .map(|entry| entry.raw.len() as u64)
                    .sum::<u64>(),
            );
        }

        if self.total_bytes <= max_bytes {
            return MempoolInsertOutcome {
                evicted,
                evicted_bytes,
                evicted_txids,
            };
        }

        let mut candidates: Vec<EvictCandidate> = self
            .entries
            .values()
            .map(|entry| EvictCandidate {
                txid: entry.txid,
                fee: entry.modified_fee(),
                size: entry.size().max(1),
                time: entry.time,
            })
            .collect();

        candidates.sort_by(cmp_evict_candidate);

        for candidate in candidates {
            if self.total_bytes <= max_bytes {
                break;
            }
            let removed = self.remove_with_descendants(&candidate.txid);
            if removed.is_empty() {
                continue;
            }
            evicted_txids.extend(removed.iter().map(|entry| entry.txid));
            evicted = evicted.saturating_add(removed.len() as u64);
            evicted_bytes = evicted_bytes.saturating_add(
                removed
                    .iter()
                    .map(|entry| entry.raw.len() as u64)
                    .sum::<u64>(),
            );
        }

        MempoolInsertOutcome {
            evicted,
            evicted_bytes,
            evicted_txids,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MempoolInsertOutcome {
    pub evicted: u64,
    pub evicted_bytes: u64,
    pub evicted_txids: Vec<Hash256>,
}

#[derive(Clone, Debug)]
struct EvictCandidate {
    txid: Hash256,
    fee: i64,
    size: usize,
    time: u64,
}

fn cmp_evict_candidate(a: &EvictCandidate, b: &EvictCandidate) -> std::cmp::Ordering {
    let fee_a = i128::from(a.fee);
    let fee_b = i128::from(b.fee);
    let size_a = a.size as i128;
    let size_b = b.size as i128;
    let left = fee_a.saturating_mul(size_b);
    let right = fee_b.saturating_mul(size_a);
    match left.cmp(&right) {
        std::cmp::Ordering::Equal => match a.time.cmp(&b.time) {
            std::cmp::Ordering::Equal => a.txid.cmp(&b.txid),
            other => other,
        },
        other => other,
    }
}

#[derive(Clone, Debug)]
pub struct MempoolPolicy {
    pub require_standard: bool,
    /// Fee rate in zatoshis/KB.
    pub min_relay_fee_per_kb: i64,
    /// Thousands of bytes per minute.
    pub limit_free_relay_kb_per_minute: u64,
    pub max_scriptsig_size: usize,
    pub max_op_return_bytes: usize,
    pub max_p2sh_sigops: u32,
    pub max_standard_tx_sigops: u32,
}

impl MempoolPolicy {
    pub fn standard(min_relay_fee_per_kb: i64, require_standard: bool) -> Self {
        let min_relay_fee_per_kb = min_relay_fee_per_kb.max(0);
        Self {
            require_standard,
            min_relay_fee_per_kb,
            limit_free_relay_kb_per_minute: DEFAULT_LIMIT_FREE_RELAY_KB_PER_MINUTE,
            max_scriptsig_size: 1650,
            max_op_return_bytes: 80,
            max_p2sh_sigops: 15,
            max_standard_tx_sigops: MAX_BLOCK_SIGOPS / 5,
        }
    }

    pub fn min_relay_fee_for_size(&self, size: usize) -> i64 {
        min_relay_fee_for_size(self.min_relay_fee_per_kb, size)
    }
}

pub fn build_mempool_entry<S: fluxd_storage::KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool_prevouts: &HashMap<OutPoint, MempoolPrevout>,
    chain_params: &ChainParams,
    flags: &ValidationFlags,
    policy: &MempoolPolicy,
    tx: Transaction,
    raw: Vec<u8>,
    limit_free: bool,
) -> Result<ValidatedEntry, MempoolError> {
    let started = Instant::now();
    let txid = tx
        .txid()
        .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidTransaction, err.to_string()))?;
    let best_height = chainstate
        .best_block()
        .map_err(|err| MempoolError::new(MempoolErrorKind::Internal, err.to_string()))?
        .map(|tip| tip.height)
        .unwrap_or(0);
    let next_height = best_height.saturating_add(1);
    let now = now_secs();
    let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);

    if tx.expiry_height > 0
        && network_upgrade_active(
            next_height,
            &chain_params.consensus.upgrades,
            UpgradeIndex::Acadia,
        )
    {
        let next_height_u32 = u32::try_from(next_height).unwrap_or(0);
        let min_expiry = next_height_u32.saturating_add(TX_EXPIRING_SOON_THRESHOLD);
        if min_expiry > tx.expiry_height {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                format!(
                    "tx-expiring-soon: expiryheight is {} but should be at least {} to avoid transaction expiring soon",
                    tx.expiry_height, min_expiry
                ),
            ));
        }
    }
    let branch_id = current_epoch_branch_id(next_height, &chain_params.consensus.upgrades);

    let mut tx_flags = flags.clone();
    tx_flags.check_shielded = false;
    validate_mempool_transaction(
        &tx,
        next_height,
        now_i64,
        &chain_params.consensus,
        &tx_flags,
    )
    .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidTransaction, err.to_string()))?;

    chainstate
        .validate_fluxnode_tx_for_mempool(&tx, &txid, next_height, chain_params)
        .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidTransaction, err.to_string()))?;

    validate_shielded_state(chainstate, &tx)?;

    let flux_rebrand_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Flux,
    );
    let require_standard = policy.require_standard;
    let mut prev_scripts = Vec::with_capacity(tx.vin.len());
    let mut spent_outpoints = Vec::with_capacity(tx.vin.len());
    let mut parents: HashSet<Hash256> = HashSet::new();
    let mut transparent_in = 0i64;
    struct PrevInfo {
        value: i64,
        script_pubkey: Vec<u8>,
        is_coinbase: bool,
        height: u32,
    }

    let mut previnfos: HashMap<OutPoint, PrevInfo> = HashMap::new();
    let mut missing_inputs: HashSet<OutPoint> = HashSet::new();

    for input in &tx.vin {
        if require_standard {
            if input.script_sig.len() > policy.max_scriptsig_size {
                return Err(MempoolError::new(
                    MempoolErrorKind::NonStandard,
                    "scriptsig-size",
                ));
            }
            if !is_push_only(&input.script_sig) {
                return Err(MempoolError::new(
                    MempoolErrorKind::NonStandard,
                    "scriptsig-not-pushonly",
                ));
            }
        }

        let prevout = match chainstate
            .utxo_entry(&input.prevout)
            .map_err(|err| MempoolError::new(MempoolErrorKind::Internal, err.to_string()))?
        {
            Some(entry) => {
                previnfos.insert(
                    input.prevout.clone(),
                    PrevInfo {
                        value: entry.value,
                        script_pubkey: entry.script_pubkey,
                        is_coinbase: entry.is_coinbase,
                        height: entry.height,
                    },
                );
                continue;
            }
            None => mempool_prevouts
                .get(&input.prevout)
                .map(|prevout| PrevInfo {
                    value: prevout.value,
                    script_pubkey: prevout.script_pubkey.clone(),
                    is_coinbase: false,
                    height: MEMPOOL_HEIGHT,
                }),
        };

        if let Some(prevout) = prevout {
            parents.insert(input.prevout.hash);
            previnfos.insert(input.prevout.clone(), prevout);
        } else {
            missing_inputs.insert(input.prevout.clone());
        }
    }

    if !missing_inputs.is_empty() {
        let mut missing_inputs: Vec<OutPoint> = missing_inputs.into_iter().collect();
        missing_inputs.sort_by(|a, b| match a.hash.cmp(&b.hash) {
            std::cmp::Ordering::Equal => a.index.cmp(&b.index),
            other => other,
        });
        return Err(MempoolError::missing_inputs(missing_inputs));
    }

    let mut prev_values = Vec::with_capacity(tx.vin.len());
    for input in &tx.vin {
        let previnfo = previnfos
            .get(&input.prevout)
            .ok_or_else(|| MempoolError::new(MempoolErrorKind::Internal, "missing prevout info"))?;
        let prev_value = previnfo.value;
        let prev_script_pubkey = &previnfo.script_pubkey;
        let prev_is_coinbase = previnfo.is_coinbase;
        let prev_height = previnfo.height;

        if prev_is_coinbase {
            let spend_height = i64::from(next_height).saturating_sub(i64::from(prev_height));
            if spend_height < COINBASE_MATURITY as i64 {
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidTransaction,
                    "premature spend of coinbase",
                ));
            }
            if chain_params.consensus.coinbase_must_be_protected
                && !flux_rebrand_active
                && !tx.vout.is_empty()
            {
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidTransaction,
                    "coinbase spend has transparent outputs",
                ));
            }
        }
        transparent_in = transparent_in.checked_add(prev_value).ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
        prev_values.push(prev_value);
        prev_scripts.push(prev_script_pubkey.clone());
        spent_outpoints.push(input.prevout.clone());
    }

    let sigops = tx_total_sigops(&tx, &prev_scripts);
    if require_standard {
        enforce_standard_inputs(&tx, &prev_scripts, policy)?;
        enforce_standard_outputs(&tx, policy)?;
    }
    if sigops > MAX_BLOCK_SIGOPS {
        return Err(MempoolError::new(
            MempoolErrorKind::InvalidTransaction,
            "bad-txns-too-many-sigops",
        ));
    }
    if sigops > policy.max_standard_tx_sigops {
        return Err(MempoolError::new(
            MempoolErrorKind::NonStandard,
            "bad-txns-too-many-sigops",
        ));
    }

    let value_out = tx_value_out(&tx)?;
    let shielded_value_in = tx_shielded_value_in(&tx)?;
    let value_in = shielded_value_in
        .checked_add(transparent_in)
        .ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
    if value_in < value_out {
        return Err(MempoolError::new(
            MempoolErrorKind::InvalidTransaction,
            "value out of range",
        ));
    }
    let fee = value_in - value_out;

    let modified_size = calculate_modified_size(&tx, raw.len());
    let priority = if tx_needs_shielded(&tx) {
        MAX_PRIORITY
    } else if modified_size == 0 {
        0.0
    } else {
        let best_height_u32 = u32::try_from(best_height.max(0)).unwrap_or(0);
        let mut inputs_priority = 0.0;
        for input in &tx.vin {
            let previnfo = previnfos.get(&input.prevout).ok_or_else(|| {
                MempoolError::new(MempoolErrorKind::Internal, "missing prevout info")
            })?;
            if previnfo.height >= best_height_u32 {
                continue;
            }
            let age = best_height_u32.saturating_sub(previnfo.height);
            inputs_priority += (previnfo.value.max(0) as f64) * (age as f64);
        }
        (inputs_priority / (modified_size as f64)).min(MAX_PRIORITY)
    };

    let mut needs_free_relay_budget = false;
    if limit_free {
        let size = raw.len();
        let min_relay_fee = policy.min_relay_fee_for_size(size);
        let mut tx_min_fee = min_relay_fee;
        if size < FREE_TX_SIZE_LIMIT {
            tx_min_fee = 0;
        }

        if (tx.join_splits.is_empty() || fee < ASYNC_RPC_OPERATION_DEFAULT_MINERS_FEE)
            && fee < tx_min_fee
        {
            return Err(MempoolError::new(
                MempoolErrorKind::InsufficientFee,
                "insufficient fee",
            ));
        }

        if fee < min_relay_fee {
            // Peek the decayed free-relay budget BEFORE script/shielded verification so an
            // exhausted budget rejects cheaply without unmetered verification, while deferring
            // the actual charge until after verification succeeds so invalid zero-fee txs
            // cannot drain the shared budget.
            check_free_relay_rate_limit(policy.limit_free_relay_kb_per_minute)?;
            needs_free_relay_budget = true;
        }
    }

    // Run expensive ECDSA script verification ONLY after all cheap standardness,
    // sigops, value-range, and fee/rate-limit checks pass.
    // Because `STANDARD_SCRIPT_VERIFY_FLAGS` is a strict superset of
    // `BLOCK_SCRIPT_VERIFY_FLAGS`, verify once on the happy path; only check
    // `BLOCK_SCRIPT_VERIFY_FLAGS` on failure to distinguish `NonStandard` from
    // consensus-invalid `InvalidScript` for peer ban scoring.
    if flags.check_script {
        let precomputed = if tx.f_overwintered {
            PrecomputedTransactionData::new(&tx).ok()
        } else {
            None
        };
        let script_flags = if require_standard {
            STANDARD_SCRIPT_VERIFY_FLAGS
        } else {
            BLOCK_SCRIPT_VERIFY_FLAGS
        };
        for (input_index, ((input, prev_script_pubkey), &prev_value)) in tx
            .vin
            .iter()
            .zip(prev_scripts.iter())
            .zip(prev_values.iter())
            .enumerate()
        {
            if let Err(err) = verify_script_with_precomputed(
                &input.script_sig,
                prev_script_pubkey,
                &tx,
                input_index,
                prev_value,
                script_flags,
                branch_id,
                precomputed.as_ref(),
            ) {
                if require_standard
                    && verify_script_with_precomputed(
                        &input.script_sig,
                        prev_script_pubkey,
                        &tx,
                        input_index,
                        prev_value,
                        BLOCK_SCRIPT_VERIFY_FLAGS,
                        branch_id,
                        precomputed.as_ref(),
                    )
                    .is_ok()
                {
                    return Err(MempoolError::new(
                        MempoolErrorKind::NonStandard,
                        err.to_string(),
                    ));
                }
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidScript,
                    err.to_string(),
                ));
            }
        }
    }

    if flags.check_shielded && tx_needs_shielded(&tx) {
        let params = flags.shielded_params.as_ref().ok_or_else(|| {
            MempoolError::new(
                MempoolErrorKind::InvalidShielded,
                "shielded parameters not loaded",
            )
        })?;
        verify_transaction(&tx, branch_id, params)
            .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidShielded, err.to_string()))?;
    }

    // Charge the shared free-relay rate limiter ONLY after script and shielded verification pass
    // so invalid zero-fee transactions cannot drain the budget for legitimate transactions.
    if needs_free_relay_budget {
        charge_free_relay_rate_limit(policy.limit_free_relay_kb_per_minute, raw.len())?;
    }

    let mut parents: Vec<Hash256> = parents.into_iter().collect();
    parents.sort();
    let was_clear_at_entry = parents.is_empty();

    let entry = MempoolEntry {
        txid,
        tx,
        raw,
        time: now,
        height: best_height,
        fee,
        value_in,
        modified_size,
        priority,
        was_clear_at_entry,
        fee_delta: 0,
        priority_delta: 0.0,
        spent_outpoints,
        parents,
        sigops,
    };
    Ok(ValidatedEntry { entry, started })
}

/// Consensus-revalidates a mempool transaction for inclusion in a candidate block at
/// `(next_height, block_time)` against current `chainstate` plus prior validated transactions in
/// the same block. Returns the transaction's total `(legacy + P2SH)` sigops on success.
#[allow(clippy::too_many_arguments)]
pub fn revalidate_mempool_tx_for_block<S: fluxd_storage::KeyValueStore>(
    chainstate: &ChainState<S>,
    in_block_prevouts: &HashMap<OutPoint, MempoolPrevout>,
    in_block_spent: &HashSet<OutPoint>,
    in_block_sprout_nullifiers: &HashSet<Hash256>,
    in_block_sapling_nullifiers: &HashSet<Hash256>,
    in_block_fluxnode_collaterals: &HashSet<OutPoint>,
    chain_params: &ChainParams,
    flags: &ValidationFlags,
    tx: &Transaction,
    txid: &Hash256,
    next_height: i32,
    block_time: i64,
) -> Result<u32, MempoolError> {
    let branch_id = current_epoch_branch_id(next_height, &chain_params.consensus.upgrades);

    let mut tx_flags = flags.clone();
    tx_flags.check_shielded = false;
    validate_mempool_transaction(
        tx,
        next_height,
        block_time,
        &chain_params.consensus,
        &tx_flags,
    )
    .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidTransaction, err.to_string()))?;

    chainstate
        .validate_fluxnode_tx_for_mempool(tx, txid, next_height, chain_params)
        .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidTransaction, err.to_string()))?;

    if let Some(collateral) = fluxnode_tx_collateral(tx) {
        if in_block_fluxnode_collaterals.contains(collateral) || in_block_spent.contains(collateral)
        {
            return Err(MempoolError::new(
                MempoolErrorKind::ConflictingInput,
                "duplicate or spent fluxnode collateral in block template",
            ));
        }
    }

    validate_shielded_state(chainstate, tx)?;
    for joinsplit in &tx.join_splits {
        for nullifier in &joinsplit.nullifiers {
            if in_block_sprout_nullifiers.contains(nullifier) {
                return Err(MempoolError::new(
                    MempoolErrorKind::ConflictingInput,
                    "duplicate sprout nullifier in block template",
                ));
            }
        }
    }
    for spend in &tx.shielded_spends {
        if in_block_sapling_nullifiers.contains(&spend.nullifier) {
            return Err(MempoolError::new(
                MempoolErrorKind::ConflictingInput,
                "duplicate sapling nullifier in block template",
            ));
        }
    }

    let flux_rebrand_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Flux,
    );
    let mut transparent_in = 0i64;
    let mut prev_scripts = Vec::with_capacity(tx.vin.len());
    let mut prev_values = Vec::with_capacity(tx.vin.len());
    let mut tx_seen_inputs: HashSet<OutPoint> = HashSet::with_capacity(tx.vin.len());

    for input in &tx.vin {
        if !tx_seen_inputs.insert(input.prevout.clone())
            || in_block_spent.contains(&input.prevout)
            || in_block_fluxnode_collaterals.contains(&input.prevout)
        {
            return Err(MempoolError::new(
                MempoolErrorKind::ConflictingInput,
                "conflicting input in block template",
            ));
        }
        let (prev_value, prev_script_pubkey, prev_is_coinbase, prev_height) = match chainstate
            .utxo_entry(&input.prevout)
            .map_err(|err| MempoolError::new(MempoolErrorKind::Internal, err.to_string()))?
        {
            Some(entry) => (
                entry.value,
                entry.script_pubkey,
                entry.is_coinbase,
                entry.height,
            ),
            None => match in_block_prevouts.get(&input.prevout) {
                Some(prevout) => (
                    prevout.value,
                    prevout.script_pubkey.clone(),
                    false,
                    MEMPOOL_HEIGHT,
                ),
                None => return Err(MempoolError::missing_inputs(vec![input.prevout.clone()])),
            },
        };

        if prev_is_coinbase {
            let spend_height = i64::from(next_height).saturating_sub(i64::from(prev_height));
            if spend_height < COINBASE_MATURITY as i64 {
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidTransaction,
                    "premature spend of coinbase",
                ));
            }
            if chain_params.consensus.coinbase_must_be_protected
                && !flux_rebrand_active
                && !tx.vout.is_empty()
            {
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidTransaction,
                    "coinbase spend has transparent outputs",
                ));
            }
        }
        transparent_in = transparent_in.checked_add(prev_value).ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
        prev_values.push(prev_value);
        prev_scripts.push(prev_script_pubkey);
    }

    let sigops = tx_total_sigops(tx, &prev_scripts);
    if sigops > MAX_BLOCK_SIGOPS {
        return Err(MempoolError::new(
            MempoolErrorKind::InvalidTransaction,
            "bad-txns-too-many-sigops",
        ));
    }

    let value_out = tx_value_out(tx)?;
    let shielded_value_in = tx_shielded_value_in(tx)?;
    let value_in = shielded_value_in
        .checked_add(transparent_in)
        .ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
    if value_in < value_out {
        return Err(MempoolError::new(
            MempoolErrorKind::InvalidTransaction,
            "value out of range",
        ));
    }

    if flags.check_script {
        let precomputed = if tx.f_overwintered {
            PrecomputedTransactionData::new(tx).ok()
        } else {
            None
        };
        for (input_index, ((input, prev_script_pubkey), &prev_value)) in tx
            .vin
            .iter()
            .zip(prev_scripts.iter())
            .zip(prev_values.iter())
            .enumerate()
        {
            verify_script_with_precomputed(
                &input.script_sig,
                prev_script_pubkey,
                tx,
                input_index,
                prev_value,
                BLOCK_SCRIPT_VERIFY_FLAGS,
                branch_id,
                precomputed.as_ref(),
            )
            .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidScript, err.to_string()))?;
        }
    }

    if flags.check_shielded && tx_needs_shielded(tx) {
        let params = flags.shielded_params.as_ref().ok_or_else(|| {
            MempoolError::new(
                MempoolErrorKind::InvalidShielded,
                "shielded parameters not loaded",
            )
        })?;
        verify_transaction(tx, branch_id, params)
            .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidShielded, err.to_string()))?;
    }

    Ok(sigops)
}

const DEFAULT_LIMIT_FREE_RELAY_KB_PER_MINUTE: u64 = 500;
const DEFAULT_BLOCK_PRIORITY_SIZE: usize = (MAX_BLOCK_SIZE as usize) / 2;
pub(crate) const FREE_TX_SIZE_LIMIT: usize = DEFAULT_BLOCK_PRIORITY_SIZE - 1000;
pub(crate) const ASYNC_RPC_OPERATION_DEFAULT_MINERS_FEE: i64 = 10_000;
const DEFAULT_MAX_ORPHANS: usize = 100;
const DEFAULT_MAX_ORPHAN_BYTES: usize = 5 * 1024 * 1024;
const MAX_ORPHAN_TX_BYTES: usize = 100 * 1024;
const DEFAULT_ORPHAN_TTL_SECS: u64 = 20 * 60;

#[derive(Default)]
pub struct OrphanProcessOutcome {
    pub accepted: Vec<OrphanAcceptedTx>,
    pub evicted: u64,
    pub evicted_bytes: u64,
    pub evicted_txids: Vec<Hash256>,
}

#[derive(Clone, Debug)]
pub struct OrphanAcceptedTx {
    pub txid: Hash256,
    pub height: u32,
    pub fee: i64,
    pub size: usize,
    pub starting_priority: f64,
    pub was_clear_at_entry: bool,
}

pub fn process_orphans_after_accept<S: fluxd_storage::KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    flags: &ValidationFlags,
    parent_txid: Hash256,
) -> OrphanProcessOutcome {
    let mut queue = VecDeque::from([parent_txid]);
    let mut visited = HashSet::new();
    let mut outcome = OrphanProcessOutcome::default();

    while let Some(parent) = queue.pop_front() {
        if !visited.insert(parent) {
            continue;
        }

        let orphans = match mempool.lock() {
            Ok(mut guard) => guard.take_orphans_for_parent(&parent),
            Err(_) => return outcome,
        };
        if orphans.is_empty() {
            continue;
        }

        for orphan in orphans {
            let OrphanTx {
                txid,
                raw: orphan_raw,
                received: _,
                missing_parents: _,
                limit_free,
            } = orphan;

            let tx = match Transaction::consensus_decode(&orphan_raw) {
                Ok(tx) => tx,
                Err(_) => continue,
            };

            let mempool_prevouts = match mempool.lock() {
                Ok(guard) => {
                    if guard.is_recent_reject(&txid) {
                        continue;
                    }
                    if guard.check_pre_verify_conflicts(&txid, &tx, false).is_err() {
                        continue;
                    }
                    guard.prevouts_for_tx(&tx)
                }
                Err(_) => return outcome,
            };

            let entry = match build_mempool_entry(
                chainstate,
                &mempool_prevouts,
                params,
                flags,
                mempool_policy,
                tx,
                orphan_raw.clone(),
                limit_free,
            ) {
                Ok(entry) => entry,
                Err(err) => {
                    if err.kind == MempoolErrorKind::MissingInput {
                        if let Ok(mut guard) = mempool.lock() {
                            guard.store_orphan(txid, orphan_raw, err.missing_inputs, limit_free);
                        }
                    }
                    continue;
                }
            };

            let height = u32::try_from(entry.height.max(0)).unwrap_or(0);
            let fee = entry.fee;
            let size = entry.size();
            let starting_priority = entry.starting_priority();
            let txid = entry.txid;
            let was_clear_at_entry = entry.was_clear_at_entry;

            let insert_outcome = match mempool.lock() {
                Ok(mut guard) => guard.insert(entry),
                Err(_) => return outcome,
            };

            match insert_outcome {
                Ok(inserted) => {
                    if inserted.evicted > 0 {
                        outcome.evicted = outcome.evicted.saturating_add(inserted.evicted);
                        outcome.evicted_bytes =
                            outcome.evicted_bytes.saturating_add(inserted.evicted_bytes);
                        outcome.evicted_txids.extend(inserted.evicted_txids);
                    }
                    outcome.accepted.push(OrphanAcceptedTx {
                        txid,
                        height,
                        fee,
                        size,
                        starting_priority,
                        was_clear_at_entry,
                    });
                    queue.push_back(txid);
                }
                Err(err) => {
                    if err.kind == MempoolErrorKind::AlreadyInMempool {
                        queue.push_back(txid);
                    }
                }
            }
        }
    }

    outcome
}

fn orphan_parent_txids(missing_inputs: &[OutPoint]) -> Vec<Hash256> {
    let mut parents = HashSet::new();
    for outpoint in missing_inputs {
        if outpoint.hash == [0u8; 32] {
            continue;
        }
        parents.insert(outpoint.hash);
    }
    let mut out: Vec<Hash256> = parents.into_iter().collect();
    out.sort();
    out.truncate(MAX_ORPHAN_PARENTS_PER_TX);
    out
}

#[derive(Debug, Default)]
struct FreeRelayLimiter {
    count: f64,
    last_time: u64,
}

fn free_relay_limiter() -> &'static Mutex<FreeRelayLimiter> {
    static LIMITER: OnceLock<Mutex<FreeRelayLimiter>> = OnceLock::new();
    LIMITER.get_or_init(|| Mutex::new(FreeRelayLimiter::default()))
}

fn check_free_relay_rate_limit(limit_kb_per_minute: u64) -> Result<(), MempoolError> {
    let threshold = (limit_kb_per_minute as f64) * 10.0 * 1000.0;

    let now = now_secs();
    let mut limiter = free_relay_limiter()
        .lock()
        .map_err(|_| MempoolError::new(MempoolErrorKind::Internal, "free relay lock poisoned"))?;

    let delta = now.saturating_sub(limiter.last_time);
    limiter.count *= (1.0_f64 - 1.0_f64 / 600.0_f64).powf(delta as f64);
    limiter.last_time = now;

    if limiter.count >= threshold {
        return Err(MempoolError::new(
            MempoolErrorKind::InsufficientFee,
            "rate limited free transaction",
        ));
    }

    Ok(())
}

fn charge_free_relay_rate_limit(limit_kb_per_minute: u64, size: usize) -> Result<(), MempoolError> {
    let threshold = (limit_kb_per_minute as f64) * 10.0 * 1000.0;

    let now = now_secs();
    let mut limiter = free_relay_limiter()
        .lock()
        .map_err(|_| MempoolError::new(MempoolErrorKind::Internal, "free relay lock poisoned"))?;

    let delta = now.saturating_sub(limiter.last_time);
    limiter.count *= (1.0_f64 - 1.0_f64 / 600.0_f64).powf(delta as f64);
    limiter.last_time = now;

    if limiter.count >= threshold {
        return Err(MempoolError::new(
            MempoolErrorKind::InsufficientFee,
            "rate limited free transaction",
        ));
    }

    limiter.count += size as f64;
    Ok(())
}

fn enforce_standard_outputs(tx: &Transaction, policy: &MempoolPolicy) -> Result<(), MempoolError> {
    let mut op_return_count = 0usize;
    for output in &tx.vout {
        if is_standard_op_return(&output.script_pubkey, policy.max_op_return_bytes) {
            op_return_count += 1;
            continue;
        }

        match classify_script_pubkey(&output.script_pubkey) {
            ScriptType::P2Pk | ScriptType::P2Pkh | ScriptType::P2Sh => {}
            ScriptType::P2Wpkh | ScriptType::P2Wsh => {
                return Err(MempoolError::new(
                    MempoolErrorKind::NonStandard,
                    "witness-program",
                ));
            }
            ScriptType::Unknown => {
                return Err(MempoolError::new(
                    MempoolErrorKind::NonStandard,
                    "scriptpubkey",
                ));
            }
        }

        if is_dust(
            output.value,
            &output.script_pubkey,
            policy.min_relay_fee_per_kb,
        ) {
            return Err(MempoolError::new(MempoolErrorKind::NonStandard, "dust"));
        }
    }

    if op_return_count > 1 {
        return Err(MempoolError::new(
            MempoolErrorKind::NonStandard,
            "multi-op-return",
        ));
    }

    Ok(())
}

fn enforce_standard_inputs(
    tx: &Transaction,
    prev_scripts: &[Vec<u8>],
    policy: &MempoolPolicy,
) -> Result<(), MempoolError> {
    let mut sigops: u32 = 0;

    for (input, prev_script) in tx.vin.iter().zip(prev_scripts.iter()) {
        let stack = parse_push_only_stack(&input.script_sig)
            .ok_or_else(|| MempoolError::new(MempoolErrorKind::NonStandard, "scriptsig"))?;

        let prev_type = classify_script_pubkey(prev_script);
        match prev_type {
            ScriptType::P2Pkh => {
                if stack.len() != 2 {
                    return Err(MempoolError::new(
                        MempoolErrorKind::NonStandard,
                        "scriptsig-args",
                    ));
                }
            }
            ScriptType::P2Pk => {
                if stack.len() != 1 {
                    return Err(MempoolError::new(
                        MempoolErrorKind::NonStandard,
                        "scriptsig-args",
                    ));
                }
            }
            ScriptType::P2Sh => {
                let redeem = stack
                    .last()
                    .filter(|item| !item.is_empty())
                    .ok_or_else(|| {
                        MempoolError::new(MempoolErrorKind::NonStandard, "p2sh-redeem")
                    })?;
                if redeem.len() > 520 {
                    return Err(MempoolError::new(
                        MempoolErrorKind::NonStandard,
                        "p2sh-redeem-size",
                    ));
                }
                let redeem_sigops = count_sigops(redeem, true).ok_or_else(|| {
                    MempoolError::new(MempoolErrorKind::NonStandard, "p2sh-redeem")
                })?;
                if redeem_sigops > policy.max_p2sh_sigops {
                    return Err(MempoolError::new(
                        MempoolErrorKind::NonStandard,
                        "p2sh-sigops",
                    ));
                }
                sigops = sigops.saturating_add(redeem_sigops);
            }
            ScriptType::P2Wpkh | ScriptType::P2Wsh | ScriptType::Unknown => {
                return Err(MempoolError::new(
                    MempoolErrorKind::NonStandard,
                    "nonstandard-input",
                ));
            }
        }
    }

    for input in &tx.vin {
        if let Some(value) = count_sigops(&input.script_sig, false) {
            sigops = sigops.saturating_add(value);
        } else {
            return Err(MempoolError::new(
                MempoolErrorKind::NonStandard,
                "scriptsig-sigops",
            ));
        }
    }
    for output in &tx.vout {
        if let Some(value) = count_sigops(&output.script_pubkey, false) {
            sigops = sigops.saturating_add(value);
        } else {
            return Err(MempoolError::new(
                MempoolErrorKind::NonStandard,
                "scriptpubkey-sigops",
            ));
        }
    }

    if sigops > policy.max_standard_tx_sigops {
        return Err(MempoolError::new(
            MempoolErrorKind::NonStandard,
            "bad-txns-too-many-sigops",
        ));
    }

    Ok(())
}

fn validate_shielded_state<S: fluxd_storage::KeyValueStore>(
    chainstate: &ChainState<S>,
    tx: &Transaction,
) -> Result<(), MempoolError> {
    for joinsplit in &tx.join_splits {
        if !chainstate
            .sprout_anchor_exists(&joinsplit.anchor)
            .map_err(|err| MempoolError::new(MempoolErrorKind::Internal, err.to_string()))?
        {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "sprout anchor not found",
            ));
        }
        for nullifier in &joinsplit.nullifiers {
            if chainstate
                .sprout_nullifier_spent(nullifier)
                .map_err(|err| MempoolError::new(MempoolErrorKind::Internal, err.to_string()))?
            {
                return Err(MempoolError::new(
                    MempoolErrorKind::InvalidTransaction,
                    "sprout nullifier already spent",
                ));
            }
        }
    }

    for spend in &tx.shielded_spends {
        if !chainstate
            .sapling_anchor_exists(&spend.anchor)
            .map_err(|err| MempoolError::new(MempoolErrorKind::Internal, err.to_string()))?
        {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "sapling anchor not found",
            ));
        }
        if chainstate
            .sapling_nullifier_spent(&spend.nullifier)
            .map_err(|err| MempoolError::new(MempoolErrorKind::Internal, err.to_string()))?
        {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "sapling nullifier already spent",
            ));
        }
    }
    Ok(())
}

fn tx_needs_shielded(tx: &Transaction) -> bool {
    !(tx.join_splits.is_empty() && tx.shielded_spends.is_empty() && tx.shielded_outputs.is_empty())
}

fn tx_value_out(tx: &Transaction) -> Result<i64, MempoolError> {
    let mut total = 0i64;
    for output in &tx.vout {
        total = total.checked_add(output.value).ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
        if !money_range(total) || output.value < 0 || output.value > MAX_MONEY {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "value out of range",
            ));
        }
    }

    if tx.value_balance <= 0 {
        let balance = -tx.value_balance;
        total = total.checked_add(balance).ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
        if !money_range(balance) || !money_range(total) {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "value out of range",
            ));
        }
    }

    for joinsplit in &tx.join_splits {
        total = total.checked_add(joinsplit.vpub_old).ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
        if !money_range(joinsplit.vpub_old) || !money_range(total) {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "value out of range",
            ));
        }
    }

    Ok(total)
}

fn tx_shielded_value_in(tx: &Transaction) -> Result<i64, MempoolError> {
    let mut total = 0i64;
    if tx.value_balance >= 0 {
        total = total.checked_add(tx.value_balance).ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
        if !money_range(tx.value_balance) || !money_range(total) {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "value out of range",
            ));
        }
    }

    for joinsplit in &tx.join_splits {
        total = total.checked_add(joinsplit.vpub_new).ok_or_else(|| {
            MempoolError::new(MempoolErrorKind::InvalidTransaction, "value out of range")
        })?;
        if !money_range(joinsplit.vpub_new) || !money_range(total) {
            return Err(MempoolError::new(
                MempoolErrorKind::InvalidTransaction,
                "value out of range",
            ));
        }
    }
    Ok(total)
}

fn calculate_modified_size(tx: &Transaction, tx_size: usize) -> usize {
    let mut size = tx_size;
    for input in &tx.vin {
        let offset = 41usize.saturating_add(110usize.min(input.script_sig.len()));
        if size > offset {
            size = size.saturating_sub(offset);
        }
    }
    size
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn min_relay_fee_for_size(min_fee_per_kb: i64, size: usize) -> i64 {
    if min_fee_per_kb <= 0 {
        return 0;
    }

    let size = i64::try_from(size).unwrap_or(i64::MAX);
    let mut fee = min_fee_per_kb.saturating_mul(size).saturating_div(1000);
    if fee == 0 {
        fee = min_fee_per_kb;
    }
    fee
}

pub(crate) fn dust_threshold(script_pubkey: &[u8], min_fee_per_kb: i64) -> Option<i64> {
    if min_fee_per_kb <= 0 || is_unspendable(script_pubkey) {
        return None;
    }
    let out_size = 8usize
        .saturating_add(compact_size_len(script_pubkey.len()))
        .saturating_add(script_pubkey.len());
    let spend_size = out_size.saturating_add(148);
    let fee = min_relay_fee_for_size(min_fee_per_kb, spend_size);
    Some(fee.saturating_mul(3))
}

pub(crate) fn is_dust(value: i64, script_pubkey: &[u8], min_fee_per_kb: i64) -> bool {
    let Some(threshold) = dust_threshold(script_pubkey, min_fee_per_kb) else {
        return false;
    };
    value < threshold
}

fn compact_size_len(value: usize) -> usize {
    if value < 0xfd {
        1
    } else if value <= 0xffff {
        3
    } else if value <= 0xffff_ffff {
        5
    } else {
        9
    }
}

fn is_unspendable(script_pubkey: &[u8]) -> bool {
    script_pubkey.first().copied() == Some(OP_RETURN)
}

const OP_0: u8 = 0x00;
const OP_1NEGATE: u8 = 0x4f;
const OP_PUSHDATA1: u8 = 0x4c;
const OP_PUSHDATA2: u8 = 0x4d;
const OP_PUSHDATA4: u8 = 0x4e;
const OP_1: u8 = 0x51;
const OP_16: u8 = 0x60;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKSIGVERIFY: u8 = 0xad;
const OP_CHECKMULTISIG: u8 = 0xae;
const OP_CHECKMULTISIGVERIFY: u8 = 0xaf;
const OP_RETURN: u8 = 0x6a;

fn is_push_only(script: &[u8]) -> bool {
    parse_push_only_stack(script).is_some()
}

fn parse_push_only_stack(script: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut cursor = 0usize;
    let mut stack = Vec::new();
    while cursor < script.len() {
        let opcode = *script.get(cursor)?;
        cursor = cursor.saturating_add(1);
        let (len, is_data) = match opcode {
            0x01..=0x4b => (opcode as usize, true),
            OP_PUSHDATA1 => (*script.get(cursor)? as usize, {
                cursor = cursor.saturating_add(1);
                true
            }),
            OP_PUSHDATA2 => {
                let lo = *script.get(cursor)? as usize;
                let hi = *script.get(cursor + 1)? as usize;
                cursor = cursor.saturating_add(2);
                ((hi << 8) | lo, true)
            }
            OP_PUSHDATA4 => {
                let b0 = *script.get(cursor)? as usize;
                let b1 = *script.get(cursor + 1)? as usize;
                let b2 = *script.get(cursor + 2)? as usize;
                let b3 = *script.get(cursor + 3)? as usize;
                cursor = cursor.saturating_add(4);
                ((b3 << 24) | (b2 << 16) | (b1 << 8) | b0, true)
            }
            OP_0 => {
                stack.push(Vec::new());
                (0, false)
            }
            OP_1NEGATE => {
                stack.push(vec![0x81]);
                (0, false)
            }
            OP_1..=OP_16 => {
                stack.push(vec![opcode - OP_1 + 1]);
                (0, false)
            }
            _ => return None,
        };

        if is_data {
            if cursor.saturating_add(len) > script.len() {
                return None;
            }
            let data = script[cursor..cursor + len].to_vec();
            stack.push(data);
            cursor = cursor.saturating_add(len);
        }
    }
    Some(stack)
}

fn count_sigops(script: &[u8], accurate: bool) -> Option<u32> {
    let mut cursor = 0usize;
    let mut last_opcode = 0u8;
    let mut count = 0u32;
    while cursor < script.len() {
        let opcode = *script.get(cursor)?;
        cursor = cursor.saturating_add(1);
        match opcode {
            0x01..=0x4b => {
                let len = opcode as usize;
                cursor = cursor.saturating_add(len);
            }
            OP_PUSHDATA1 => {
                let len = *script.get(cursor)? as usize;
                cursor = cursor.saturating_add(1 + len);
            }
            OP_PUSHDATA2 => {
                let lo = *script.get(cursor)? as usize;
                let hi = *script.get(cursor + 1)? as usize;
                let len = (hi << 8) | lo;
                cursor = cursor.saturating_add(2 + len);
            }
            OP_PUSHDATA4 => {
                let b0 = *script.get(cursor)? as usize;
                let b1 = *script.get(cursor + 1)? as usize;
                let b2 = *script.get(cursor + 2)? as usize;
                let b3 = *script.get(cursor + 3)? as usize;
                let len = (b3 << 24) | (b2 << 16) | (b1 << 8) | b0;
                cursor = cursor.saturating_add(4 + len);
            }
            OP_CHECKSIG | OP_CHECKSIGVERIFY => {
                count = count.saturating_add(1);
            }
            OP_CHECKMULTISIG | OP_CHECKMULTISIGVERIFY => {
                let add = if accurate {
                    decode_op_n(last_opcode).unwrap_or(20) as u32
                } else {
                    20
                };
                count = count.saturating_add(add);
            }
            _ => {}
        }
        if cursor > script.len() {
            return None;
        }
        last_opcode = opcode;
    }
    Some(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_primitives::transaction::{TxIn, TxOut};

    fn dummy_tx(vin: Vec<TxIn>, vout: Vec<TxOut>) -> Transaction {
        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin,
            vout,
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

    #[test]
    fn remove_with_descendants_handles_deep_chain_without_stack_overflow() {
        const CHAIN_LEN: usize = 5_000;
        let mut mempool = Mempool::new(64 * 1024 * 1024);
        let mut prev_txid = [0u8; 32];
        let mut root_txid = [0u8; 32];

        for i in 0..CHAIN_LEN {
            let mut txid = [0u8; 32];
            txid[..8].copy_from_slice(&(i as u64 + 1).to_le_bytes());
            if i == 0 {
                root_txid = txid;
            }
            let prevout = OutPoint {
                hash: prev_txid,
                index: 0,
            };
            let tx = dummy_tx(
                vec![TxIn {
                    prevout: prevout.clone(),
                    script_sig: Vec::new(),
                    sequence: u32::MAX,
                }],
                vec![TxOut {
                    value: 1_000,
                    script_pubkey: vec![0x51],
                }],
            );
            let entry = MempoolEntry {
                txid,
                tx,
                raw: vec![0u8; 64],
                time: 1,
                height: 1,
                fee: 100,
                value_in: 1_100,
                modified_size: 64,
                priority: 0.0,
                was_clear_at_entry: false,
                fee_delta: 0,
                priority_delta: 0.0,
                spent_outpoints: vec![prevout],
                parents: if i > 0 { vec![prev_txid] } else { Vec::new() },
                sigops: 0,
            };
            mempool.restore_entry_directly(entry);
            prev_txid = txid;
        }

        assert_eq!(mempool.entries.len(), CHAIN_LEN);
        let removed = mempool.remove_with_descendants(&root_txid);
        assert_eq!(removed.len(), CHAIN_LEN);
        assert!(mempool.entries.is_empty());
    }

    #[test]
    fn remove_mined_parent_detaches_children() {
        let parent_txid: Hash256 = [1u8; 32];
        let child_txid: Hash256 = [2u8; 32];
        let parent_outpoint = OutPoint {
            hash: parent_txid,
            index: 0,
        };

        let parent_entry = MempoolEntry {
            txid: parent_txid,
            tx: dummy_tx(
                Vec::new(),
                vec![TxOut {
                    value: 50,
                    script_pubkey: vec![0x51],
                }],
            ),
            raw: vec![0u8; 10],
            time: 0,
            height: 0,
            fee: 0,
            value_in: 0,
            modified_size: 0,
            priority: 0.0,
            was_clear_at_entry: true,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: Vec::new(),
            parents: Vec::new(),
            sigops: 0,
        };
        let child_entry = MempoolEntry {
            txid: child_txid,
            tx: dummy_tx(
                vec![TxIn {
                    prevout: parent_outpoint.clone(),
                    script_sig: Vec::new(),
                    sequence: 0,
                }],
                vec![TxOut {
                    value: 25,
                    script_pubkey: vec![0x51],
                }],
            ),
            raw: vec![0u8; 10],
            time: 0,
            height: 0,
            fee: 0,
            value_in: 0,
            modified_size: 0,
            priority: 0.0,
            was_clear_at_entry: false,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: vec![parent_outpoint],
            parents: vec![parent_txid],
            sigops: 0,
        };

        let mut mempool = Mempool::new(0);
        mempool.insert(parent_entry).expect("insert parent");
        mempool.insert(child_entry).expect("insert child");

        assert!(mempool
            .children
            .get(&parent_txid)
            .is_some_and(|children| children.contains(&child_txid)));

        let removed = mempool.remove(&parent_txid).expect("remove parent");
        assert_eq!(removed.txid, parent_txid);

        let child = mempool.entries.get(&child_txid).expect("child remains");
        assert!(child.parents.is_empty());
        assert!(!mempool.children.contains_key(&parent_txid));
    }

    #[test]
    fn remove_with_descendants_removes_entire_subtree() {
        let parent_txid: Hash256 = [1u8; 32];
        let child_txid: Hash256 = [2u8; 32];
        let parent_outpoint = OutPoint {
            hash: parent_txid,
            index: 0,
        };

        let parent_entry = MempoolEntry {
            txid: parent_txid,
            tx: dummy_tx(
                Vec::new(),
                vec![TxOut {
                    value: 50,
                    script_pubkey: vec![0x51],
                }],
            ),
            raw: vec![0u8; 10],
            time: 0,
            height: 0,
            fee: 0,
            value_in: 0,
            modified_size: 0,
            priority: 0.0,
            was_clear_at_entry: true,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: Vec::new(),
            parents: Vec::new(),
            sigops: 0,
        };
        let child_entry = MempoolEntry {
            txid: child_txid,
            tx: dummy_tx(
                vec![TxIn {
                    prevout: parent_outpoint.clone(),
                    script_sig: Vec::new(),
                    sequence: 0,
                }],
                vec![TxOut {
                    value: 25,
                    script_pubkey: vec![0x51],
                }],
            ),
            raw: vec![0u8; 10],
            time: 0,
            height: 0,
            fee: 0,
            value_in: 0,
            modified_size: 0,
            priority: 0.0,
            was_clear_at_entry: false,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: vec![parent_outpoint],
            parents: vec![parent_txid],
            sigops: 0,
        };

        let mut mempool = Mempool::new(0);
        mempool.insert(parent_entry).expect("insert parent");
        mempool.insert(child_entry).expect("insert child");

        let removed = mempool.remove_with_descendants(&parent_txid);
        let removed_ids: HashSet<Hash256> = removed.into_iter().map(|entry| entry.txid).collect();
        assert!(removed_ids.contains(&parent_txid));
        assert!(removed_ids.contains(&child_txid));
        assert!(mempool.entries.is_empty());
        assert!(mempool.children.is_empty());
    }
}

fn decode_op_n(opcode: u8) -> Option<u8> {
    match opcode {
        OP_0 => Some(0),
        OP_1..=OP_16 => Some(opcode - OP_1 + 1),
        _ => None,
    }
}

pub(crate) fn is_standard_op_return(script_pubkey: &[u8], max_bytes: usize) -> bool {
    if script_pubkey.first().copied() != Some(OP_RETURN) {
        return false;
    }
    if script_pubkey.len() == 1 {
        return true;
    }

    let mut cursor = 1usize;
    let opcode = match script_pubkey.get(cursor) {
        Some(opcode) => *opcode,
        None => return false,
    };
    cursor = cursor.saturating_add(1);

    let len = match opcode {
        0x01..=0x4b => opcode as usize,
        OP_PUSHDATA1 => {
            let len = match script_pubkey.get(cursor) {
                Some(byte) => *byte as usize,
                None => return false,
            };
            cursor = cursor.saturating_add(1);
            len
        }
        OP_PUSHDATA2 => {
            let lo = match script_pubkey.get(cursor) {
                Some(byte) => *byte as usize,
                None => return false,
            };
            let hi = match script_pubkey.get(cursor + 1) {
                Some(byte) => *byte as usize,
                None => return false,
            };
            cursor = cursor.saturating_add(2);
            (hi << 8) | lo
        }
        OP_PUSHDATA4 => {
            let b0 = match script_pubkey.get(cursor) {
                Some(byte) => *byte as usize,
                None => return false,
            };
            let b1 = match script_pubkey.get(cursor + 1) {
                Some(byte) => *byte as usize,
                None => return false,
            };
            let b2 = match script_pubkey.get(cursor + 2) {
                Some(byte) => *byte as usize,
                None => return false,
            };
            let b3 = match script_pubkey.get(cursor + 3) {
                Some(byte) => *byte as usize,
                None => return false,
            };
            cursor = cursor.saturating_add(4);
            (b3 << 24) | (b2 << 16) | (b1 << 8) | b0
        }
        OP_0 | OP_1NEGATE | OP_1..=OP_16 => 0,
        _ => return false,
    };

    if len > max_bytes {
        return false;
    }
    cursor.saturating_add(len) == script_pubkey.len()
}

#[cfg(test)]
mod rbf_tests {
    use super::*;
    use fluxd_primitives::transaction::{TxIn, TxOut};

    fn dummy_entry(
        txid_byte: u8,
        prev_hash: u8,
        prev_idx: u32,
        sequence: u32,
        fee: i64,
        size: usize,
        parents: Vec<Hash256>,
    ) -> MempoolEntry {
        let outpoint = OutPoint {
            hash: [prev_hash; 32],
            index: prev_idx,
        };
        let tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: outpoint.clone(),
                script_sig: Vec::new(),
                sequence,
            }],
            vout: vec![TxOut {
                value: 100_000,
                script_pubkey: vec![0x51],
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
        MempoolEntry {
            txid: [txid_byte; 32],
            tx,
            raw: vec![0u8; size],
            time: 1_700_000_000,
            height: 100,
            fee,
            value_in: 100_000 + fee,
            modified_size: size,
            priority: 0.0,
            was_clear_at_entry: true,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: vec![outpoint],
            parents,
            sigops: 0,
        }
    }

    #[test]
    fn bip125_rbf_replaces_signaling_tx_and_descendants_and_rejects_non_signaling() {
        let mut pool = Mempool::new(10 * 1024 * 1024);

        // Non-RBF tx (sequence = 0xffffffff) cannot be replaced.
        let final_tx = dummy_entry(1, 0xaa, 0, 0xffff_ffff, 1_000, 200, vec![]);
        pool.insert(final_tx).expect("insert final");
        let attempt = dummy_entry(2, 0xaa, 0, 0xffff_fffd, 50_000, 200, vec![]);
        assert!(!pool.can_replace_conflicts(&attempt.tx));
        let err = pool
            .insert_with_rbf(attempt, 1_000)
            .expect_err("must reject non-RBF conflict");
        assert_eq!(err.kind, MempoolErrorKind::ConflictingInput);

        // Opt-in RBF parent (sequence = 0xfffffffd) + unconfirmed child.
        let parent = dummy_entry(10, 0xbb, 0, 0xffff_fffd, 2_000, 200, vec![]);
        let child = dummy_entry(11, 10, 0, 0xffff_ffff, 3_000, 200, vec![[10; 32]]);
        pool.insert(parent).expect("insert rbf parent");
        pool.insert(child).expect("insert child");

        // Insufficient fee (5_000 == parent+child, fails incremental fee 1_000).
        let low_rep = dummy_entry(12, 0xbb, 0, 0xffff_fffd, 5_500, 200, vec![]);
        assert!(pool.can_replace_conflicts(&low_rep.tx));
        let err = pool
            .insert_with_rbf(low_rep, 1_000)
            .expect_err("must reject insufficient fee");
        assert_eq!(err.kind, MempoolErrorKind::InsufficientFee);

        // Valid replacement pays > 2_000 + 3_000 + 1_000 = 6_000 and higher feerate.
        let good_rep = dummy_entry(13, 0xbb, 0, 0xffff_fffd, 7_000, 200, vec![]);
        let outcome = pool
            .insert_with_rbf(good_rep, 1_000)
            .expect("valid RBF replacement");
        assert_eq!(outcome.evicted, 2);
        assert!(pool.contains(&[13; 32]));
        assert!(!pool.contains(&[10; 32]));
        assert!(!pool.contains(&[11; 32]));
    }

    #[test]
    fn orphan_tx_size_is_capped_and_rbf_rolls_back_on_mempool_full() {
        let mut pool = Mempool::new(500);

        // Oversized (>100 KiB) orphan transactions must be rejected.
        let missing = vec![OutPoint {
            hash: [0x99; 32],
            index: 0,
        }];
        pool.store_orphan(
            [0x51; 32],
            vec![0u8; MAX_ORPHAN_TX_BYTES + 1],
            missing.clone(),
            true,
        );
        assert!(!pool.has_orphan(&[0x51; 32]));
        pool.store_orphan([0x52; 32], vec![0u8; 256], missing, true);
        assert!(pool.has_orphan(&[0x52; 32]));

        // Insert a 200-byte opt-in RBF tx into a 500-byte mempool, then try replacing with a
        // 600-byte tx that fails with MempoolFull; original tx must remain intact.
        let orig = dummy_entry(20, 0xcc, 0, 0xffff_fffd, 2_000, 200, vec![]);
        pool.insert(orig).expect("insert orig");
        let oversized_rep = dummy_entry(21, 0xcc, 0, 0xffff_fffd, 50_000, 600, vec![]);
        let err = pool
            .insert_with_rbf(oversized_rep, 1_000)
            .expect_err("oversized replacement must fail");
        assert_eq!(err.kind, MempoolErrorKind::MempoolFull);
        assert!(
            pool.contains(&[20; 32]),
            "original transaction must be restored after failed RBF insert"
        );
    }

    #[test]
    fn failed_rbf_preserves_unrelated_txs_and_does_not_double_apply_fee_delta() {
        let mut pool = Mempool::new(500);

        // Unrelated low-feerate tx (100B, 2 sat/B) and high-feerate tx (200B, 50 sat/B).
        let unrelated_low = dummy_entry(30, 0xd1, 0, 0xffff_ffff, 200, 100, vec![]);
        let unrelated_high = dummy_entry(31, 0xd2, 0, 0xffff_ffff, 10_000, 200, vec![]);
        // Opt-in RBF tx (200B, base fee 1_000) with a +500 fee_delta / +1.5 priority_delta.
        let orig = dummy_entry(32, 0xd3, 0, 0xffff_fffd, 1_000, 200, vec![]);
        pool.insert(unrelated_low).expect("insert unrelated low");
        pool.insert(unrelated_high).expect("insert unrelated high");
        pool.insert(orig).expect("insert orig");
        pool.prioritise_transaction([32; 32], 1.5, 500);
        assert_eq!(pool.bytes(), 500);

        let rev_before = pool.revision();

        // Replacement fits max_bytes (450 <= 500) and satisfies BIP 125 rules against `orig`
        // (fee 4_000 >= 1_500 + 1_000, feerate 8.89 > 7.5 sat/B), but cannot survive eviction
        // against `unrelated_high` (200B + 450B = 650B > 500B, and 8.89 < 50 sat/B).
        let doomed_rep = dummy_entry(33, 0xd3, 0, 0xffff_fffd, 4_000, 450, vec![]);
        let err = pool
            .insert_with_rbf(doomed_rep, 1_000)
            .expect_err("replacement that cannot fit must fail with MempoolFull");
        assert_eq!(err.kind, MempoolErrorKind::MempoolFull);

        // Unrelated low-feerate tx must NOT have been evicted by the failed RBF attempt.
        assert!(pool.contains(&[30; 32]));
        assert!(pool.contains(&[31; 32]));
        assert!(pool.contains(&[32; 32]));
        assert!(!pool.contains(&[33; 32]));
        assert_eq!(pool.bytes(), 500);
        assert_eq!(pool.revision(), rev_before);

        // Prioritisation deltas on `orig` must NOT be double-applied.
        let orig_after = pool.get(&[32; 32]).expect("orig intact");
        assert_eq!(orig_after.fee_delta, 500);
        assert_eq!(orig_after.priority_delta, 1.5);

        // Directly exercise `restore_entry_directly` rollback on a prioritised parent + child
        // to ensure internal maps are restored verbatim without re-applying deltas.
        let mut pool2 = Mempool::new(1024);
        let parent = dummy_entry(40, 0xe1, 0, 0xffff_fffd, 2_000, 200, vec![]);
        let child = dummy_entry(41, 40, 0, 0xffff_ffff, 1_000, 150, vec![[40; 32]]);
        pool2.insert(parent).expect("insert parent");
        pool2.insert(child).expect("insert child");
        pool2.prioritise_transaction([40; 32], 2.0, 750);
        pool2.prioritise_transaction([41; 32], 0.5, 250);

        let removed = pool2.remove_with_descendants(&[40; 32]);
        assert_eq!(removed.len(), 2);
        assert_eq!(pool2.bytes(), 0);
        for prev in removed.into_iter().rev() {
            pool2.restore_entry_directly(prev);
        }
        assert_eq!(pool2.bytes(), 350);
        assert_eq!(pool2.get(&[40; 32]).unwrap().fee_delta, 750);
        assert_eq!(pool2.get(&[40; 32]).unwrap().priority_delta, 2.0);
        assert_eq!(pool2.get(&[41; 32]).unwrap().fee_delta, 250);
        assert_eq!(pool2.get(&[41; 32]).unwrap().priority_delta, 0.5);
        assert!(pool2.is_spent(&OutPoint {
            hash: [0xe1; 32],
            index: 0,
        }));
        assert!(pool2
            .children
            .get(&[40; 32])
            .is_some_and(|c| c.contains(&[41; 32])));
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use std::sync::Arc;

    use fluxd_chainstate::flatfiles::FlatFileStore;
    use fluxd_chainstate::utxo::{OutPointKey, UtxoEntry};
    use fluxd_consensus::block_subsidy;
    use fluxd_consensus::params::{chain_params, Network};
    use fluxd_primitives::block::{Block, BlockHeader};
    use fluxd_primitives::hash::hash160;
    use fluxd_primitives::transaction::{
        FluxnodeStartV5, JoinSplit, SpendDescription, SproutProof, TxIn, TxOut,
        FLUXNODE_TX_VERSION, GROTH_PROOF_SIZE, ZC_NOTE_CIPHERTEXT_SIZE,
    };
    use fluxd_storage::memory::MemoryStore;
    use fluxd_storage::{Column, WriteBatch};

    fn setup_regtest_chainstate(
        tag: &str,
    ) -> (ChainState<MemoryStore>, ChainParams, std::path::PathBuf) {
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();

        let store = Arc::new(MemoryStore::new());
        let tmp_dir = std::env::temp_dir().join(format!(
            "fluxd-mempool-sec-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let blocks_store =
            FlatFileStore::new(tmp_dir.join("blocks"), 16 * 1024 * 1024).expect("blocks store");
        let undo_store =
            FlatFileStore::new(tmp_dir.join("undo"), 16 * 1024 * 1024).expect("undo store");
        let chainstate = ChainState::new(store, blocks_store, undo_store);

        let genesis_coinbase = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: block_subsidy(0, &params.consensus),
                script_pubkey: vec![0x51],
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
        let genesis_txid = genesis_coinbase.txid().expect("genesis txid");
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: genesis_txid,
                final_sapling_root: [0u8; 32],
                time: params.consensus.genesis_time as u32,
                bits: 0x200f_0f0f,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![genesis_coinbase],
        };
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        params.consensus.hash_genesis_block = genesis.header.hash();

        let flags = ValidationFlags {
            check_pow: false,
            ..Default::default()
        };
        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate.commit_batch(hdr_batch).expect("commit header");
        let conn = chainstate
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&genesis_bytes),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(conn).expect("commit genesis");
        (chainstate, params, tmp_dir)
    }

    fn seed_utxo(
        chainstate: &ChainState<MemoryStore>,
        outpoint: &OutPoint,
        value: i64,
        script_pubkey: Vec<u8>,
    ) {
        let entry = UtxoEntry {
            value,
            script_pubkey,
            height: 0,
            tx_version: None,
            is_coinbase: false,
        };
        let mut batch = WriteBatch::new();
        batch.put(
            Column::Utxo,
            OutPointKey::new(outpoint).as_bytes(),
            entry.encode(),
        );
        chainstate.commit_batch(batch).expect("commit utxo");
    }

    fn make_p2sh_script_pubkey(redeem_script: &[u8]) -> Vec<u8> {
        let mut spk = Vec::with_capacity(23);
        spk.push(0xa9); // OP_HASH160
        spk.push(0x14); // push 20 bytes
        spk.extend_from_slice(&hash160(redeem_script));
        spk.push(0x87); // OP_EQUAL
        spk
    }

    fn push_script_bytes(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if data.len() <= 0x4b {
            out.push(data.len() as u8);
        } else if data.len() <= 0xff {
            out.push(0x4c); // OP_PUSHDATA1
            out.push(data.len() as u8);
        } else {
            out.push(0x4d); // OP_PUSHDATA2
            out.extend_from_slice(&(data.len() as u16).to_le_bytes());
        }
        out.extend_from_slice(data);
        out
    }

    fn make_p2pkh_script(hash: [u8; 20]) -> Vec<u8> {
        let mut out = Vec::with_capacity(25);
        out.push(0x76); // OP_DUP
        out.push(0xa9); // OP_HASH160
        out.push(0x14);
        out.extend_from_slice(&hash);
        out.push(0x88); // OP_EQUALVERIFY
        out.push(0xac); // OP_CHECKSIG
        out
    }

    fn make_base_tx(vin: Vec<TxIn>, vout: Vec<TxOut>, expiry_height: u32) -> Transaction {
        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin,
            vout,
            lock_time: 0,
            expiry_height,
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

    fn make_fluxnode_start_entry(
        txid_byte: u8,
        collateral: OutPoint,
        sig_time: u32,
        size: usize,
    ) -> MempoolEntry {
        let tx = Transaction {
            f_overwintered: false,
            version: FLUXNODE_TX_VERSION,
            version_group_id: 0,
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
            fluxnode: Some(FluxnodeTx::V5(FluxnodeTxV5::Start(FluxnodeStartV5 {
                collateral,
                collateral_pubkey: vec![0x02; 33],
                pubkey: vec![0x03; 33],
                sig_time,
                sig: vec![0x30; 64],
            }))),
        };
        let txid = [txid_byte; 32];
        MempoolEntry {
            txid,
            tx,
            raw: vec![0u8; size],
            time: 1_700_000_000,
            height: 100,
            fee: 0,
            value_in: 0,
            modified_size: size,
            priority: 0.0,
            was_clear_at_entry: true,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: Vec::new(),
            parents: Vec::new(),
            sigops: 0,
        }
    }

    #[test]
    fn build_mempool_entry_counts_p2sh_sigops_unconditionally() {
        let (chainstate, params, tmp_dir) = setup_regtest_chainstate("p2sh-sigops");

        // Redeem script: OP_1 OP_IF OP_1 OP_ELSE <150x OP_CHECKMULTISIG> OP_ENDIF
        // Executes OP_1 (passes script check), 153 ops <= 201, 155 bytes <= 520,
        // and carries 150 * 20 = 3,000 P2SH sigops with 0 legacy input sigops.
        let mut redeem = vec![0x51, 0x63, 0x51, 0x67];
        redeem.extend(std::iter::repeat_n(0xaeu8, 150));
        redeem.push(0x68);
        let prev_spk = make_p2sh_script_pubkey(&redeem);
        let outpoint = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        seed_utxo(&chainstate, &outpoint, 50_000, prev_spk);

        let tx = make_base_tx(
            vec![TxIn {
                prevout: outpoint,
                script_sig: push_script_bytes(&redeem),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 40_000,
                script_pubkey: make_p2pkh_script([0x22; 20]), // +1 legacy sigop
            }],
            0,
        );
        let raw = tx.consensus_encode().expect("encode tx");
        let policy = MempoolPolicy::standard(1_000, false);
        let flags = ValidationFlags {
            check_script: true,
            check_shielded: false,
            ..Default::default()
        };

        let entry = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &policy,
            tx,
            raw,
            false,
        )
        .expect("build mempool entry with P2SH sigops");
        assert_eq!(entry.sigops, 3_001);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn build_mempool_entry_rejects_value_and_fee_before_script_verification() {
        let (chainstate, params, tmp_dir) = setup_regtest_chainstate("pre-fee-script");

        // UTXO with OP_FALSE scriptPubKey: script verification ALWAYS fails if reached!
        let bad_script_outpoint = OutPoint {
            hash: [0x31; 32],
            index: 0,
        };
        seed_utxo(&chainstate, &bad_script_outpoint, 50_000, vec![0x00]);

        let policy = MempoolPolicy::standard(1_000, false);
        let flags = ValidationFlags {
            check_script: true,
            check_shielded: false,
            ..Default::default()
        };

        // 1. value_in < value_out must fail with InvalidTransaction BEFORE script verification.
        let over_spend_tx = make_base_tx(
            vec![TxIn {
                prevout: bad_script_outpoint.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 60_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let over_spend_raw = over_spend_tx.consensus_encode().expect("encode");
        let err = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &policy,
            over_spend_tx,
            over_spend_raw,
            true,
        )
        .err()
        .expect("must reject value_in < value_out");
        assert_eq!(err.kind, MempoolErrorKind::InvalidTransaction);

        // 2. Insufficient fee (size >= FREE_TX_SIZE_LIMIT, fee = 0) must fail with InsufficientFee
        //    BEFORE running script verification on the OP_FALSE input.
        let low_fee_tx = make_base_tx(
            vec![TxIn {
                prevout: bad_script_outpoint.clone(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 50_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let err = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &policy,
            low_fee_tx,
            vec![0u8; FREE_TX_SIZE_LIMIT],
            true,
        )
        .err()
        .expect("must reject insufficient fee");
        assert_eq!(err.kind, MempoolErrorKind::InsufficientFee);

        // 3. With valid value & fee, script verification runs and returns InvalidScript.
        let valid_fee_tx = make_base_tx(
            vec![TxIn {
                prevout: bad_script_outpoint,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 40_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let valid_fee_raw = valid_fee_tx.consensus_encode().expect("encode");
        let err = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &policy,
            valid_fee_tx,
            valid_fee_raw,
            false,
        )
        .err()
        .expect("must reject invalid script once fee passes");
        assert_eq!(err.kind, MempoolErrorKind::InvalidScript);

        // 4. Standard-only script violation (CLEANSTACK fails under STANDARD_SCRIPT_VERIFY_FLAGS,
        //    but passes BLOCK_SCRIPT_VERIFY_FLAGS) must be classified as NonStandard (not InvalidScript).
        let dirty_redeem = vec![0x51, 0x51]; // leaves [1, 1] on stack -> CLEANSTACK fail only
        let dirty_outpoint = OutPoint {
            hash: [0x32; 32],
            index: 0,
        };
        seed_utxo(
            &chainstate,
            &dirty_outpoint,
            50_000,
            make_p2sh_script_pubkey(&dirty_redeem),
        );
        let dirty_tx = make_base_tx(
            vec![TxIn {
                prevout: dirty_outpoint,
                script_sig: push_script_bytes(&dirty_redeem),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 40_000,
                script_pubkey: make_p2pkh_script([0x44; 20]),
            }],
            0,
        );
        let dirty_raw = dirty_tx.consensus_encode().expect("encode");
        let std_policy = MempoolPolicy::standard(1_000, true);
        let err = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &std_policy,
            dirty_tx,
            dirty_raw,
            false,
        )
        .err()
        .expect("must reject CLEANSTACK under standard policy");
        assert_eq!(err.kind, MempoolErrorKind::NonStandard);

        // 5. L-5: An invalid-script zero-fee transaction must NOT drain the shared free-relay
        //    rate limiter budget (which is charged only after script verification succeeds).
        let free_bad_op = OutPoint {
            hash: [0x33; 32],
            index: 0,
        };
        seed_utxo(&chainstate, &free_bad_op, 50_000, vec![0x00]); // OP_FALSE
        let free_bad_tx = make_base_tx(
            vec![TxIn {
                prevout: free_bad_op,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 50_000, // 0 fee
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let free_bad_raw = free_bad_tx.consensus_encode().expect("encode");
        let tight_policy = MempoolPolicy {
            limit_free_relay_kb_per_minute: 1, // tiny budget: 1 KB/min
            ..MempoolPolicy::standard(1_000, false)
        };
        for _ in 0..8 {
            let err = build_mempool_entry(
                &chainstate,
                &HashMap::new(),
                &params,
                &flags,
                &tight_policy,
                free_bad_tx.clone(),
                free_bad_raw.clone(),
                true,
            )
            .err()
            .expect("invalid script zero-fee tx must fail");
            assert_eq!(
                err.kind,
                MempoolErrorKind::InvalidScript,
                "invalid script zero-fee tx must fail script verify without hitting free-relay rate limit"
            );
        }
        // Conversely, when the budget IS exhausted (limit=0 KB/min), a zero-fee tx MUST be
        // rejected cheaply as InsufficientFee BEFORE script verification runs.
        let zero_budget_policy = MempoolPolicy {
            limit_free_relay_kb_per_minute: 0,
            ..MempoolPolicy::standard(1_000, false)
        };
        let err = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &zero_budget_policy,
            free_bad_tx,
            free_bad_raw,
            true,
        )
        .err()
        .expect("exhausted free-relay budget must short-circuit before script verification");
        assert_eq!(err.kind, MempoolErrorKind::InsufficientFee);

        // 6. L-6: Unconditional MAX_STANDARD_TX_SIGOPS (4,000) cap applies even when
        //    require_standard == false (matching C++ main.cpp:2256-2264).
        let huge_sigop_op = OutPoint {
            hash: [0x34; 32],
            index: 0,
        };
        seed_utxo(&chainstate, &huge_sigop_op, 50_000, vec![0x51]);
        let mut huge_outputs = Vec::new();
        // 205 outputs * 20 OP_CHECKMULTISIG sigops = 4,100 > 4,000 (yet < MAX_BLOCK_SIGOPS 20,000).
        for _ in 0..205 {
            huge_outputs.push(TxOut {
                value: 100,
                script_pubkey: vec![0xae], // OP_CHECKMULTISIG => 20 legacy sigops
            });
        }
        let huge_sigop_tx = make_base_tx(
            vec![TxIn {
                prevout: huge_sigop_op,
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            huge_outputs,
            0,
        );
        let huge_sigop_raw = huge_sigop_tx.consensus_encode().expect("encode");
        let err = build_mempool_entry(
            &chainstate,
            &HashMap::new(),
            &params,
            &flags,
            &policy,
            huge_sigop_tx,
            huge_sigop_raw,
            false,
        )
        .err()
        .expect("tx exceeding 4000 sigops must be rejected even with require_standard=false");
        assert_eq!(err.kind, MempoolErrorKind::NonStandard);
        assert!(err.message.contains("bad-txns-too-many-sigops"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn fluxnode_collateral_uniqueness_replaces_newer_sig_time_and_rejects_older_or_equal() {
        let mut pool = Mempool::new(10 * 1024 * 1024);
        let collateral = OutPoint {
            hash: [0xaa; 32],
            index: 0,
        };

        let tx1 = make_fluxnode_start_entry(1, collateral.clone(), 1_000, 200);
        pool.insert(tx1).expect("insert initial fluxnode START");
        assert_eq!(pool.fluxnode_tx_for_collateral(&collateral), Some([1; 32]));
        assert_eq!(pool.size(), 1);
        assert_eq!(pool.bytes(), 200);

        // Equal sig_time must be rejected.
        let tx_eq = make_fluxnode_start_entry(2, collateral.clone(), 1_000, 210);
        let err = pool
            .insert(tx_eq)
            .expect_err("equal sig_time must be rejected");
        assert_eq!(err.kind, MempoolErrorKind::ConflictingInput);
        assert_eq!(
            err.message,
            "fluxnode-tx-outpoint-sigTime-older-cant-replace"
        );
        assert_eq!(pool.fluxnode_tx_for_collateral(&collateral), Some([1; 32]));
        assert!(pool.contains(&[1; 32]));
        assert!(!pool.contains(&[2; 32]));

        // Older sig_time must be rejected.
        let tx_older = make_fluxnode_start_entry(3, collateral.clone(), 999, 210);
        let err = pool
            .insert(tx_older)
            .expect_err("older sig_time must be rejected");
        assert_eq!(err.kind, MempoolErrorKind::ConflictingInput);
        assert_eq!(pool.fluxnode_tx_for_collateral(&collateral), Some([1; 32]));

        // Strictly newer sig_time replaces the existing mempool tx for that collateral.
        let tx_newer = make_fluxnode_start_entry(4, collateral.clone(), 1_001, 240);
        let outcome = pool
            .insert(tx_newer)
            .expect("newer sig_time must replace older entry");
        assert_eq!(outcome.evicted, 1);
        assert_eq!(outcome.evicted_bytes, 200);
        assert_eq!(outcome.evicted_txids, vec![[1; 32]]);
        assert!(!pool.contains(&[1; 32]));
        assert!(pool.contains(&[4; 32]));
        assert_eq!(pool.fluxnode_tx_for_collateral(&collateral), Some([4; 32]));
        assert_eq!(pool.size(), 1);
        assert_eq!(pool.bytes(), 240);

        // Removing the entry cleans up `fluxnode_by_collateral`.
        pool.remove(&[4; 32]).expect("remove fluxnode tx");
        assert_eq!(pool.fluxnode_tx_for_collateral(&collateral), None);
        assert_eq!(pool.bytes(), 0);

        // `clear` also cleans up `fluxnode_by_collateral`.
        let tx_again = make_fluxnode_start_entry(5, collateral.clone(), 500, 180);
        pool.insert(tx_again).expect("insert after remove");
        assert_eq!(pool.fluxnode_tx_for_collateral(&collateral), Some([5; 32]));
        pool.clear();
        assert_eq!(pool.fluxnode_tx_for_collateral(&collateral), None);
        assert_eq!(pool.size(), 0);
        assert_eq!(pool.bytes(), 0);
    }

    #[test]
    fn remove_conflicts_for_block_purges_nullifiers_collaterals_and_expired() {
        let mut pool = Mempool::new(10 * 1024 * 1024);

        let dummy_entry_for_tx =
            |tx: Transaction, fee: i64, parents: Vec<Hash256>| -> (Hash256, MempoolEntry) {
                let txid = tx.txid().expect("txid");
                let spent_outpoints = tx.vin.iter().map(|i| i.prevout.clone()).collect();
                let entry = MempoolEntry {
                    txid,
                    tx,
                    raw: vec![0u8; 100],
                    time: 1_700_000_000,
                    height: 99,
                    fee,
                    value_in: 10_000 + fee,
                    modified_size: 100,
                    priority: 0.0,
                    was_clear_at_entry: parents.is_empty(),
                    fee_delta: 0,
                    priority_delta: 0.0,
                    spent_outpoints,
                    parents,
                    sigops: 0,
                };
                (txid, entry)
            };

        // 1. Mined parent + unconfirmed child (child must survive, detached).
        let mined_parent_tx = make_base_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: [0x01; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 10_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let (mined_parent_id, mined_parent_entry) =
            dummy_entry_for_tx(mined_parent_tx.clone(), 1_000, vec![]);
        let child_of_mined_tx = make_base_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: mined_parent_id,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 9_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let (child_of_mined_id, child_of_mined_entry) =
            dummy_entry_for_tx(child_of_mined_tx, 1_000, vec![mined_parent_id]);

        // 2. Conflicting Sprout nullifier + descendant.
        let sprout_nf: Hash256 = [0x55; 32];
        let mut mempool_sprout_tx = make_base_tx(
            Vec::new(),
            vec![TxOut {
                value: 5_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        mempool_sprout_tx.f_overwintered = true;
        mempool_sprout_tx.version = 4;
        mempool_sprout_tx.version_group_id =
            fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID;
        mempool_sprout_tx.join_splits.push(JoinSplit {
            vpub_old: 0,
            vpub_new: 6_000,
            anchor: [0x12; 32],
            nullifiers: [sprout_nf, [0x56; 32]],
            commitments: [[0u8; 32]; 2],
            ephemeral_key: [0u8; 32],
            random_seed: [0u8; 32],
            macs: [[0u8; 32]; 2],
            proof: SproutProof::Groth([0u8; GROTH_PROOF_SIZE]),
            ciphertexts: [[0u8; ZC_NOTE_CIPHERTEXT_SIZE]; 2],
        });
        let (sprout_conflict_id, sprout_conflict_entry) =
            dummy_entry_for_tx(mempool_sprout_tx, 1_000, vec![]);
        let sprout_child_tx = make_base_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: sprout_conflict_id,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 4_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let (sprout_child_id, sprout_child_entry) =
            dummy_entry_for_tx(sprout_child_tx, 1_000, vec![sprout_conflict_id]);

        // 3. Conflicting Sapling nullifier + descendant.
        let sapling_nf: Hash256 = [0x66; 32];
        let mut mempool_sapling_tx = make_base_tx(
            Vec::new(),
            vec![TxOut {
                value: 5_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        mempool_sapling_tx.f_overwintered = true;
        mempool_sapling_tx.version = 4;
        mempool_sapling_tx.version_group_id =
            fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID;
        mempool_sapling_tx.shielded_spends.push(SpendDescription {
            cv: [0u8; 32],
            anchor: [0x13; 32],
            nullifier: sapling_nf,
            rk: [0u8; 32],
            zkproof: [0u8; GROTH_PROOF_SIZE],
            spend_auth_sig: [0u8; 64],
        });
        let (sapling_conflict_id, sapling_conflict_entry) =
            dummy_entry_for_tx(mempool_sapling_tx, 1_000, vec![]);
        let sapling_child_tx = make_base_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: sapling_conflict_id,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 4_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let (sapling_child_id, sapling_child_entry) =
            dummy_entry_for_tx(sapling_child_tx, 1_000, vec![sapling_conflict_id]);

        // 4. Conflicting FluxNode collateral (mined different FluxNode tx for same collateral)
        //    + FluxNode tx whose collateral UTXO was spent by a mined transparent tx.
        let fn_collateral_a = OutPoint {
            hash: [0x77; 32],
            index: 0,
        };
        let fn_collateral_b = OutPoint {
            hash: [0x78; 32],
            index: 1,
        };
        let fn_mempool_a = make_fluxnode_start_entry(0x7a, fn_collateral_a.clone(), 2_000, 150);
        let fn_mempool_b = make_fluxnode_start_entry(0x7b, fn_collateral_b.clone(), 2_000, 150);

        // 5. Expired tx (expiry_height = 100) + its child, plus unexpired boundary tx (expiry = 101).
        let expired_tx = make_base_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: [0x88; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 8_000,
                script_pubkey: vec![0x51],
            }],
            100,
        );
        let (expired_id, expired_entry) = dummy_entry_for_tx(expired_tx, 1_000, vec![]);
        let expired_child_tx = make_base_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: expired_id,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 7_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let (expired_child_id, expired_child_entry) =
            dummy_entry_for_tx(expired_child_tx, 1_000, vec![expired_id]);

        let boundary_tx = make_base_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: [0x89; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 8_000,
                script_pubkey: vec![0x51],
            }],
            101,
        );
        let (boundary_id, boundary_entry) = dummy_entry_for_tx(boundary_tx, 1_000, vec![]);

        for entry in [
            mined_parent_entry,
            child_of_mined_entry,
            sprout_conflict_entry,
            sprout_child_entry,
            sapling_conflict_entry,
            sapling_child_entry,
            fn_mempool_a,
            fn_mempool_b,
            expired_entry,
            expired_child_entry,
            boundary_entry,
        ] {
            pool.insert(entry).expect("insert mempool entry");
        }
        assert_eq!(pool.size(), 11);

        // Build mined block containing conflicting Sprout tx, conflicting Sapling tx,
        // competing FluxNode tx for `fn_collateral_a`, and transparent tx spending `fn_collateral_b`.
        let mut mined_sprout_tx = make_base_tx(
            Vec::new(),
            vec![TxOut {
                value: 4_500,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        mined_sprout_tx.f_overwintered = true;
        mined_sprout_tx.version = 4;
        mined_sprout_tx.version_group_id = fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID;
        mined_sprout_tx.join_splits.push(JoinSplit {
            vpub_old: 0,
            vpub_new: 6_000,
            anchor: [0x12; 32],
            nullifiers: [sprout_nf, [0x99; 32]],
            commitments: [[0u8; 32]; 2],
            ephemeral_key: [0u8; 32],
            random_seed: [0u8; 32],
            macs: [[0u8; 32]; 2],
            proof: SproutProof::Groth([0u8; GROTH_PROOF_SIZE]),
            ciphertexts: [[0u8; ZC_NOTE_CIPHERTEXT_SIZE]; 2],
        });

        let mut mined_sapling_tx = make_base_tx(
            Vec::new(),
            vec![TxOut {
                value: 4_500,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        mined_sapling_tx.f_overwintered = true;
        mined_sapling_tx.version = 4;
        mined_sapling_tx.version_group_id = fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID;
        mined_sapling_tx.shielded_spends.push(SpendDescription {
            cv: [0u8; 32],
            anchor: [0x13; 32],
            nullifier: sapling_nf,
            rk: [0u8; 32],
            zkproof: [0u8; GROTH_PROOF_SIZE],
            spend_auth_sig: [0u8; 64],
        });

        let mined_fn_tx = make_fluxnode_start_entry(0x7c, fn_collateral_a.clone(), 1_500, 150).tx;
        let mined_spend_fn_collateral = make_base_tx(
            vec![TxIn {
                prevout: fn_collateral_b.clone(),
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let coinbase = make_base_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );

        let block = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: [0u8; 32],
                final_sapling_root: [0u8; 32],
                time: 1_700_000_000,
                bits: 0x200f_0f0f,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![
                coinbase.clone(),
                mined_parent_tx,
                mined_sprout_tx,
                mined_sapling_tx,
                mined_fn_tx,
                mined_spend_fn_collateral,
            ],
        };

        let removed = pool.remove_conflicts_for_block(&block, 101);
        assert_eq!(removed, 9);
        // Survivors: child_of_mined (detached) + boundary_tx (expiry == 101, valid at height 101).
        assert_eq!(pool.size(), 2);
        assert!(pool.contains(&child_of_mined_id));
        assert!(pool.get(&child_of_mined_id).unwrap().parents.is_empty());
        assert!(pool.contains(&boundary_id));

        assert!(!pool.contains(&mined_parent_id));
        assert!(!pool.contains(&sprout_conflict_id));
        assert!(!pool.contains(&sprout_child_id));
        assert!(!pool.contains(&sapling_conflict_id));
        assert!(!pool.contains(&sapling_child_id));
        assert!(!pool.contains(&[0x7a; 32]));
        assert!(!pool.contains(&[0x7b; 32]));
        assert!(!pool.contains(&expired_id));
        assert!(!pool.contains(&expired_child_id));
        assert_eq!(pool.sprout_nullifier_spender(&sprout_nf), None);
        assert_eq!(pool.sapling_nullifier_spender(&sapling_nf), None);
        assert_eq!(pool.fluxnode_tx_for_collateral(&fn_collateral_a), None);
        assert_eq!(pool.fluxnode_tx_for_collateral(&fn_collateral_b), None);

        // Even on a coinbase-only block at next_height = 102, boundary_tx (expiry 101) is purged!
        let coinbase_only = Block {
            header: block.header,
            transactions: vec![coinbase],
        };
        let expired_removed = pool.remove_conflicts_for_block(&coinbase_only, 102);
        assert_eq!(expired_removed, 1);
        assert!(!pool.contains(&boundary_id));
        assert!(pool.contains(&child_of_mined_id));
    }

    #[test]
    fn mempool_enforces_ancestor_and_descendant_package_limits() {
        let mut pool = Mempool::new(64 * 1024 * 1024);

        let mk_chain_entry = |id: u64, parent: Option<Hash256>, size: usize| -> MempoolEntry {
            let mut txid = [0u8; 32];
            txid[..8].copy_from_slice(&id.to_le_bytes());
            let prevout = OutPoint {
                hash: parent.unwrap_or([0xff; 32]),
                index: id as u32,
            };
            let tx = make_base_tx(
                vec![TxIn {
                    prevout: prevout.clone(),
                    script_sig: Vec::new(),
                    sequence: u32::MAX,
                }],
                vec![TxOut {
                    value: 10_000,
                    script_pubkey: vec![0x51],
                }],
                0,
            );
            MempoolEntry {
                txid,
                tx,
                raw: vec![0u8; size],
                time: 1_700_000_000,
                height: 100,
                fee: 1_000,
                value_in: 11_000,
                modified_size: size,
                priority: 0.0,
                was_clear_at_entry: parent.is_none(),
                fee_delta: 0,
                priority_delta: 0.0,
                spent_outpoints: vec![prevout],
                parents: parent.into_iter().collect(),
                sigops: 0,
            }
        };

        // 1. Linear chain of MAX_MEMPOOL_ANCESTORS (25) succeeds; 26th tx is rejected.
        let mut prev: Option<Hash256> = None;
        for i in 1..=(MAX_MEMPOOL_ANCESTORS as u64) {
            let entry = mk_chain_entry(i, prev, 200);
            let txid = entry.txid;
            pool.insert(entry).expect("within ancestor limit");
            prev = Some(txid);
        }
        let too_deep = mk_chain_entry((MAX_MEMPOOL_ANCESTORS + 1) as u64, prev, 200);
        let err = pool
            .insert(too_deep)
            .expect_err("26th tx in chain must be rejected");
        assert_eq!(err.kind, MempoolErrorKind::InvalidTransaction);
        assert!(err.message.contains("too-long-mempool-chain"));

        // 2. Fan-out of > MAX_MEMPOOL_DESCENDANTS (25) off one parent is rejected.
        let mut pool2 = Mempool::new(64 * 1024 * 1024);
        let root = mk_chain_entry(100, None, 200);
        let root_id = root.txid;
        pool2.insert(root).expect("insert root");
        for i in 1..(MAX_MEMPOOL_DESCENDANTS as u64) {
            let child = mk_chain_entry(100 + i, Some(root_id), 200);
            pool2.insert(child).expect("within descendant limit");
        }
        let extra_child = mk_chain_entry(200, Some(root_id), 200);
        let err = pool2
            .insert(extra_child)
            .expect_err("exceeding descendant limit must be rejected");
        assert_eq!(err.kind, MempoolErrorKind::InvalidTransaction);
        assert!(err.message.contains("too-long-mempool-chain"));

        // 3. Ancestor package byte limit (> MAX_ANCESTOR_PACKAGE_BYTES = 101 KiB) is rejected.
        let mut pool3 = Mempool::new(64 * 1024 * 1024);
        let big_parent = mk_chain_entry(300, None, 60 * 1024);
        let big_parent_id = big_parent.txid;
        pool3.insert(big_parent).expect("insert 60 KiB parent");
        let big_child = mk_chain_entry(301, Some(big_parent_id), 50 * 1024);
        let err = pool3
            .insert(big_child)
            .expect_err("110 KiB ancestor package must be rejected");
        assert_eq!(err.kind, MempoolErrorKind::InvalidTransaction);
        assert!(err.message.contains("too-long-mempool-chain"));
    }

    #[test]
    fn mempool_scripthash_secondary_index_tracks_insert_remove_and_clear() {
        let mut pool = Mempool::new(64 * 1024 * 1024);
        let script_a = vec![
            0x76, 0xa9, 0x14, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11,
            0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x88, 0xac,
        ];
        let script_b = vec![
            0x76, 0xa9, 0x14, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22,
            0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x88, 0xac,
        ];
        let sh_a = fluxd_primitives::hash::scripthash_from_script_pubkey(&script_a);
        let sh_b = fluxd_primitives::hash::scripthash_from_script_pubkey(&script_b);

        let parent_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![fluxd_primitives::transaction::TxIn {
                prevout: OutPoint {
                    hash: [0x01; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![fluxd_primitives::transaction::TxOut {
                value: 50_000,
                script_pubkey: script_a.clone(),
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
        let parent_txid = parent_tx.txid().expect("parent txid");
        let parent_raw = parent_tx.consensus_encode().expect("parent raw");
        let parent_size = parent_raw.len();
        pool.insert(MempoolEntry {
            txid: parent_txid,
            tx: parent_tx,
            raw: parent_raw,
            time: 1_700_000_000,
            height: 100,
            fee: 1_000,
            value_in: 51_000,
            modified_size: parent_size,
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

        let child_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![fluxd_primitives::transaction::TxIn {
                prevout: OutPoint {
                    hash: parent_txid,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![fluxd_primitives::transaction::TxOut {
                value: 49_000,
                script_pubkey: script_b.clone(),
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
        let child_txid = child_tx.txid().expect("child txid");
        let child_raw = child_tx.consensus_encode().expect("child raw");
        let child_size = child_raw.len();
        pool.insert(MempoolEntry {
            txid: child_txid,
            tx: child_tx,
            raw: child_raw,
            time: 1_700_000_001,
            height: 100,
            fee: 1_000,
            value_in: 50_000,
            modified_size: child_size,
            priority: 0.0,
            was_clear_at_entry: false,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: vec![OutPoint {
                hash: parent_txid,
                index: 0,
            }],
            parents: vec![parent_txid],
            sigops: 1,
        })
        .expect("insert child");

        // Parent pays script_a; child spends script_a (unconfirmed parent) and pays script_b.
        let txs_a = pool.txids_for_scripthash(&sh_a).expect("sh_a indexed");
        assert_eq!(txs_a.len(), 2);
        assert!(txs_a.contains(&parent_txid));
        assert!(txs_a.contains(&child_txid));
        let txs_b = pool.txids_for_scripthash(&sh_b).expect("sh_b indexed");
        assert_eq!(txs_b.len(), 1);
        assert!(txs_b.contains(&child_txid));

        // Removing child cleans up sh_b completely and leaves only parent under sh_a.
        assert!(pool.remove(&child_txid).is_some());
        assert!(pool.txids_for_scripthash(&sh_b).is_none());
        let txs_a_after = pool
            .txids_for_scripthash(&sh_a)
            .expect("parent still in sh_a");
        assert_eq!(txs_a_after.len(), 1);
        assert!(txs_a_after.contains(&parent_txid));

        // Clear removes all secondary index entries.
        pool.clear();
        assert!(pool.txids_for_scripthash(&sh_a).is_none());
        assert!(pool.scripthashes_for_tx(&parent_txid).is_none());
    }

    #[test]
    fn pre_verify_conflict_check_rejects_transparent_shielded_and_fluxnode_conflicts_before_proofs()
    {
        let mut pool = Mempool::new(10 * 1024 * 1024);
        let mk_entry =
            |tx: Transaction, fee: i64, parents: Vec<Hash256>| -> (Hash256, MempoolEntry) {
                let txid = tx.txid().expect("txid");
                let raw = tx.consensus_encode().expect("encode");
                let size = raw.len();
                let spent_outpoints = tx.vin.iter().map(|vin| vin.prevout.clone()).collect();
                (
                    txid,
                    MempoolEntry {
                        txid,
                        tx,
                        raw,
                        time: 1_700_000_000,
                        height: 100,
                        fee,
                        value_in: fee + 10_000,
                        modified_size: size,
                        priority: 0.0,
                        was_clear_at_entry: true,
                        fee_delta: 0,
                        priority_delta: 0.0,
                        spent_outpoints,
                        parents,
                        sigops: 1,
                    },
                )
            };

        let shared_outpoint = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        let tx_t = make_base_tx(
            vec![TxIn {
                prevout: shared_outpoint.clone(),
                script_sig: vec![0x51],
                sequence: u32::MAX, // non-RBF
            }],
            vec![TxOut {
                value: 10_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let (tx_t_id, entry_t) = mk_entry(tx_t.clone(), 1_000, vec![]);
        pool.insert(entry_t).expect("insert transparent");

        // Duplicate txid rejected before verification.
        assert_eq!(
            pool.check_pre_verify_conflicts(&tx_t_id, &tx_t, false)
                .expect_err("duplicate")
                .kind,
            MempoolErrorKind::AlreadyInMempool
        );

        // Conflicting transparent tx carrying heavy synthetic Sapling outputs is rejected
        // immediately by pre-verify conflict check without touching Groth16 verification.
        let mut conflict_t = make_base_tx(
            vec![TxIn {
                prevout: shared_outpoint,
                script_sig: vec![0x52],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 9_000,
                script_pubkey: vec![0x51],
            }],
            1,
        );
        conflict_t.f_overwintered = true;
        conflict_t.version = 4;
        conflict_t.version_group_id = fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID;
        for i in 0..64u8 {
            conflict_t
                .shielded_outputs
                .push(fluxd_primitives::transaction::OutputDescription {
                    cv: [i; 32],
                    cm: [i; 32],
                    ephemeral_key: [i; 32],
                    enc_ciphertext: [0u8; 580],
                    out_ciphertext: [0u8; 80],
                    zkproof: [0u8; GROTH_PROOF_SIZE],
                });
        }
        let conflict_t_id = conflict_t.txid().expect("conflict txid");
        assert_eq!(
            pool.check_pre_verify_conflicts(&conflict_t_id, &conflict_t, true)
                .expect_err("non-signaling conflict must fail pre-verify even with allow_rbf")
                .kind,
            MempoolErrorKind::ConflictingInput
        );
        // Verify cost estimator weights shielded proofs heavily.
        let conflict_len = conflict_t.consensus_encode().expect("enc").len();
        let tx_t_len = tx_t.consensus_encode().expect("enc").len();
        assert!(
            estimate_tx_verify_cost(&conflict_t, conflict_len)
                > estimate_tx_verify_cost(&tx_t, tx_t_len) * 20
        );

        // Sprout nullifier conflict rejected before Groth16 verification.
        let sprout_nf = [0x44; 32];
        let mut sprout_tx = make_base_tx(Vec::new(), Vec::new(), 0);
        sprout_tx.f_overwintered = true;
        sprout_tx.version = 4;
        sprout_tx.version_group_id = fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID;
        sprout_tx.join_splits.push(JoinSplit {
            vpub_old: 0,
            vpub_new: 1_000,
            anchor: [0x22; 32],
            nullifiers: [sprout_nf, [0x45; 32]],
            commitments: [[0u8; 32]; 2],
            ephemeral_key: [0u8; 32],
            random_seed: [0u8; 32],
            macs: [[0u8; 32]; 2],
            proof: SproutProof::Groth([0u8; GROTH_PROOF_SIZE]),
            ciphertexts: [[0u8; ZC_NOTE_CIPHERTEXT_SIZE]; 2],
        });
        let (_sprout_id, sprout_entry) = mk_entry(sprout_tx.clone(), 1_000, vec![]);
        pool.insert(sprout_entry).expect("insert sprout");
        let mut sprout_conflict = sprout_tx;
        sprout_conflict.lock_time = 9;
        let sprout_conflict_id = sprout_conflict.txid().expect("sprout conflict id");
        assert_eq!(
            pool.check_pre_verify_conflicts(&sprout_conflict_id, &sprout_conflict, true)
                .expect_err("sprout nullifier conflict")
                .kind,
            MempoolErrorKind::ConflictingInput
        );

        // Sapling nullifier conflict rejected before Groth16 verification.
        let sapling_nf = [0x66; 32];
        let mut sapling_tx = make_base_tx(Vec::new(), Vec::new(), 0);
        sapling_tx.f_overwintered = true;
        sapling_tx.version = 4;
        sapling_tx.version_group_id = fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID;
        sapling_tx.shielded_spends.push(SpendDescription {
            cv: [0u8; 32],
            anchor: [0x23; 32],
            nullifier: sapling_nf,
            rk: [0u8; 32],
            zkproof: [0u8; GROTH_PROOF_SIZE],
            spend_auth_sig: [0u8; 64],
        });
        let (_sapling_id, sapling_entry) = mk_entry(sapling_tx.clone(), 1_000, vec![]);
        pool.insert(sapling_entry).expect("insert sapling");
        let mut sapling_conflict = sapling_tx;
        sapling_conflict.lock_time = 11;
        let sapling_conflict_id = sapling_conflict.txid().expect("sapling conflict id");
        assert_eq!(
            pool.check_pre_verify_conflicts(&sapling_conflict_id, &sapling_conflict, true)
                .expect_err("sapling nullifier conflict")
                .kind,
            MempoolErrorKind::ConflictingInput
        );

        // FluxNode collateral conflict: older/equal sig_time rejected, newer sig_time allowed.
        let fn_collateral = OutPoint {
            hash: [0x77; 32],
            index: 0,
        };
        let make_fn_tx = |sig_time: u32| Transaction {
            f_overwintered: false,
            version: 5,
            version_group_id: 0,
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
            fluxnode: Some(FluxnodeTx::V5(FluxnodeTxV5::Start(FluxnodeStartV5 {
                collateral: fn_collateral.clone(),
                collateral_pubkey: vec![0x02; 33],
                pubkey: vec![0x03; 33],
                sig_time,
                sig: vec![0x01; 65],
            }))),
        };
        let fn_orig = make_fn_tx(1_700_000_100);
        let (_fn_id, fn_entry) = mk_entry(fn_orig, 0, vec![]);
        pool.insert(fn_entry).expect("insert fluxnode tx");

        let fn_older = make_fn_tx(1_700_000_050);
        let fn_older_id = fn_older.txid().expect("older fn id");
        assert_eq!(
            pool.check_pre_verify_conflicts(&fn_older_id, &fn_older, false)
                .expect_err("older fluxnode sig_time must be rejected")
                .kind,
            MempoolErrorKind::ConflictingInput
        );
        let fn_newer = make_fn_tx(1_700_000_200);
        let fn_newer_id = fn_newer.txid().expect("newer fn id");
        assert!(pool
            .check_pre_verify_conflicts(&fn_newer_id, &fn_newer, false)
            .is_ok());

        // Rolling reject cache records, hits in O(1), and clears on remove/clear.
        assert!(!pool.is_recent_reject(&conflict_t_id));
        pool.mark_recent_reject(conflict_t_id);
        assert!(pool.is_recent_reject(&conflict_t_id));
        pool.remove(&tx_t_id);
        assert!(
            !pool.is_recent_reject(&conflict_t_id),
            "removing a mempool tx must clear reject cache so previously conflicting txs can retry"
        );
    }

    #[test]
    fn tx_verify_limiter_throttles_heavy_shielded_work_across_connections() {
        let limiter = TxVerifyLimiter::default();
        let peer_ip: std::net::IpAddr = "203.0.113.55".parse().expect("ip");
        let t0 = std::time::Instant::now();

        // Exhaust the per-IP burst budget across multiple connections with heavy shielded costs.
        let heavy_cost = 25_000u64;
        assert!(limiter.try_consume_at(peer_ip, heavy_cost, t0));
        assert!(limiter.try_consume_at(peer_ip, heavy_cost, t0));
        // Next heavy tx from the same IP (even on a new connection) is throttled immediately.
        assert!(!limiter.try_consume_at(peer_ip, heavy_cost, t0));

        // Another IP remains completely unaffected.
        let other_ip: std::net::IpAddr = "198.51.100.77".parse().expect("other ip");
        assert!(limiter.try_consume_at(other_ip, heavy_cost, t0));

        // After refill time elapses, budget recovers.
        let later = t0 + std::time::Duration::from_secs(10);
        assert!(limiter.try_consume_at(peer_ip, heavy_cost, later));
    }

    #[test]
    fn snapshot_topological_orders_parent_before_child_even_when_child_txid_sorts_first() {
        let mut pool = Mempool::new(10 * 1024 * 1024);

        // Find a (parent, child) pair where child_txid < parent_txid lexicographically.
        let mut chosen = None;
        for nonce in 0u32..512 {
            let parent = make_base_tx(
                vec![TxIn {
                    prevout: OutPoint {
                        hash: [0x99; 32],
                        index: nonce,
                    },
                    script_sig: vec![0x51],
                    sequence: u32::MAX,
                }],
                vec![TxOut {
                    value: 50_000,
                    script_pubkey: vec![0x51],
                }],
                nonce,
            );
            let parent_id = parent.txid().expect("parent txid");
            let child = make_base_tx(
                vec![TxIn {
                    prevout: OutPoint {
                        hash: parent_id,
                        index: 0,
                    },
                    script_sig: vec![0x51],
                    sequence: u32::MAX,
                }],
                vec![TxOut {
                    value: 49_000,
                    script_pubkey: vec![0x51],
                }],
                nonce,
            );
            let child_id = child.txid().expect("child txid");
            if child_id < parent_id {
                chosen = Some((parent, parent_id, child, child_id));
                break;
            }
        }
        let (parent, parent_id, child, child_id) = chosen.expect("found child_txid < parent_txid");
        assert!(child_id < parent_id);

        let parent_raw = parent.consensus_encode().expect("enc parent");
        let parent_size = parent_raw.len();
        let parent_spent = parent.vin.iter().map(|v| v.prevout.clone()).collect();
        pool.insert(MempoolEntry {
            txid: parent_id,
            tx: parent,
            raw: parent_raw,
            time: 1_700_000_000,
            height: 100,
            fee: 1_000,
            value_in: 51_000,
            modified_size: parent_size,
            priority: 0.0,
            was_clear_at_entry: true,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: parent_spent,
            parents: Vec::new(),
            sigops: 1,
        })
        .expect("insert parent");

        let child_raw = child.consensus_encode().expect("enc child");
        let child_size = child_raw.len();
        let child_spent = child.vin.iter().map(|v| v.prevout.clone()).collect();
        pool.insert(MempoolEntry {
            txid: child_id,
            tx: child,
            raw: child_raw,
            time: 1_700_000_001,
            height: 100,
            fee: 1_000,
            value_in: 50_000,
            modified_size: child_size,
            priority: 0.0,
            was_clear_at_entry: false,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: child_spent,
            parents: vec![parent_id],
            sigops: 1,
        })
        .expect("insert child");

        let ordered = pool.snapshot_topological();
        let txids: Vec<Hash256> = ordered.into_iter().map(|(id, _)| id).collect();
        assert_eq!(txids, vec![parent_id, child_id]);
    }

    #[test]
    fn orphan_parent_index_is_capped_per_transaction() {
        let mut pool = Mempool::new(10 * 1024 * 1024);
        let mut inputs = Vec::new();
        let mut missing = Vec::new();
        for i in 0..(MAX_ORPHAN_PARENTS_PER_TX + 32) {
            let mut hash = [0u8; 32];
            hash[..8].copy_from_slice(&(i as u64).to_le_bytes());
            let outpoint = OutPoint { hash, index: 0 };
            inputs.push(TxIn {
                prevout: outpoint.clone(),
                script_sig: vec![0x51],
                sequence: u32::MAX,
            });
            missing.push(outpoint);
        }
        let orphan_tx = make_base_tx(
            inputs,
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
            0,
        );
        let orphan_txid = orphan_tx.txid().expect("txid");
        let orphan_raw = orphan_tx.consensus_encode().expect("encode");
        pool.store_orphan(orphan_txid, orphan_raw, missing, true);
        assert_eq!(pool.orphan_count(), 1);
        assert!(
            pool.orphans_by_parent.len() <= MAX_ORPHAN_PARENTS_PER_TX,
            "orphan parent index must be capped at {} per tx (got {})",
            MAX_ORPHAN_PARENTS_PER_TX,
            pool.orphans_by_parent.len()
        );
    }
}
