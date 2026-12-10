use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::{validate_mempool_transaction, ValidationFlags};
use fluxd_consensus::constants::{
    COINBASE_MATURITY, MAX_BLOCK_SIGOPS, MAX_BLOCK_SIZE, TX_EXPIRING_SOON_THRESHOLD,
};
use fluxd_consensus::money::{money_range, MAX_MONEY};
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::upgrades::{current_epoch_branch_id, network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{
    verify_script_with_precomputed, BLOCK_SCRIPT_VERIFY_FLAGS, STANDARD_SCRIPT_VERIFY_FLAGS,
};
use fluxd_script::sighash::PrecomputedTransactionData;
use fluxd_script::standard::{classify_script_pubkey, ScriptType};
use fluxd_shielded::verify_transaction;

use crate::stats::hash256_to_hex;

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
    children: HashMap<Hash256, Vec<Hash256>>,
    prioritisations: HashMap<Hash256, Prioritisation>,
    orphans: HashMap<Hash256, OrphanTx>,
    orphans_by_parent: HashMap<Hash256, Vec<Hash256>>,
    orphan_bytes: usize,
    total_bytes: usize,
    max_bytes: usize,
    revision: u64,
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
            children: HashMap::new(),
            prioritisations: HashMap::new(),
            orphans: HashMap::new(),
            orphans_by_parent: HashMap::new(),
            orphan_bytes: 0,
            total_bytes: 0,
            max_bytes,
            revision: 0,
        }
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

    pub fn spender(&self, outpoint: &OutPoint) -> Option<Hash256> {
        self.spent.get(outpoint).copied()
    }

    pub fn sprout_nullifier_spender(&self, nullifier: &Hash256) -> Option<Hash256> {
        self.sprout_nullifiers.get(nullifier).copied()
    }

    pub fn sapling_nullifier_spender(&self, nullifier: &Hash256) -> Option<Hash256> {
        self.sapling_nullifiers.get(nullifier).copied()
    }

    pub fn size(&self) -> usize {
        self.entries.len()
    }

    pub fn bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn usage(&self) -> usize {
        self.total_bytes
    }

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

    pub fn orphan_count(&self) -> usize {
        self.orphans.len()
    }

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

    pub fn insert(&mut self, entry: MempoolEntry) -> Result<MempoolInsertOutcome, MempoolError> {
        let mut entry = entry;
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
        if self.max_bytes > 0
            && !self.can_fit_with_eviction(&entry, entry.modified_fee(), &HashSet::new())
        {
            return Err(MempoolError::new(
                MempoolErrorKind::MempoolFull,
                "mempool full",
            ));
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
        self.total_bytes = self.total_bytes.saturating_add(entry.raw.len());
        self.entries.insert(entry.txid, entry);
        for parent in parents {
            let children = self.children.entry(parent).or_default();
            if !children.contains(&inserted_txid) {
                children.push(inserted_txid);
            }
        }
        self.revision = self.revision.saturating_add(1);

        let mut outcome = MempoolInsertOutcome::default();
        if self.max_bytes > 0 && self.total_bytes > self.max_bytes {
            outcome = self.evict_to_fit();
        }

        if self.max_bytes > 0 && !self.entries.contains_key(&inserted_txid) {
            return Err(MempoolError::new(
                MempoolErrorKind::MempoolFull,
                "mempool full",
            ));
        }

        if let Some(zmq) = crate::zmq_publisher() {
            if let Some(inserted) = self.entries.get(&inserted_txid) {
                zmq.notify_tx(&inserted_txid, Some(inserted.raw.as_slice()));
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
    pub fn can_replace_conflicts(&self, tx: &Transaction) -> bool {
        let conflicts = self.collect_conflicts(tx);
        !conflicts.is_empty() && conflicts.iter().all(|cid| self.is_replaceable(cid))
    }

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

        let mut candidates: Vec<EvictCandidate> = self
            .entries
            .values()
            .filter(|e| !excluded.contains(&e.txid))
            .map(|e| EvictCandidate {
                txid: e.txid,
                fee: e.modified_fee(),
                size: e.size().max(1),
                time: e.time,
            })
            .collect();
        candidates.push(EvictCandidate {
            txid: entry.txid,
            fee: entry_modified_fee,
            size: entry.size().max(1),
            time: entry.time,
        });

        candidates.sort_by(|a, b| {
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
        });

        let mut sim_removed: HashSet<Hash256> = HashSet::new();
        for candidate in candidates {
            if sim_bytes <= self.max_bytes {
                break;
            }
            if candidate.txid == entry.txid {
                return false;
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
    pub fn insert_with_rbf(
        &mut self,
        entry: MempoolEntry,
        min_incremental_fee: i64,
    ) -> Result<MempoolInsertOutcome, MempoolError> {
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
            return self.insert(entry);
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
        // prioritisation deltas or re-emitting ZMQ notifications if `self.insert(entry)` fails.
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

        let mut outcome = match self.insert(entry) {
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

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    fn evict_to_fit(&mut self) -> MempoolInsertOutcome {
        let max_bytes = self.max_bytes;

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

        candidates.sort_by(|a, b| {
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
        });

        let mut evicted = 0u64;
        let mut evicted_bytes = 0u64;
        let mut evicted_txids: Vec<Hash256> = Vec::new();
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
) -> Result<MempoolEntry, MempoolError> {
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

    let precomputed = if flags.check_script && tx.f_overwintered {
        PrecomputedTransactionData::new(&tx).ok()
    } else {
        None
    };

    for (input_index, input) in tx.vin.iter().enumerate() {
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
        if flags.check_script {
            let script_flags = if require_standard {
                STANDARD_SCRIPT_VERIFY_FLAGS
            } else {
                BLOCK_SCRIPT_VERIFY_FLAGS
            };
            verify_script_with_precomputed(
                &input.script_sig,
                prev_script_pubkey,
                &tx,
                input_index,
                prev_value,
                script_flags,
                branch_id,
                precomputed.as_ref(),
            )
            .map_err(|err| MempoolError::new(MempoolErrorKind::InvalidScript, err.to_string()))?;

            if require_standard {
                verify_script_with_precomputed(
                    &input.script_sig,
                    prev_script_pubkey,
                    &tx,
                    input_index,
                    prev_value,
                    BLOCK_SCRIPT_VERIFY_FLAGS,
                    branch_id,
                    precomputed.as_ref(),
                )
                .map_err(|err| {
                    MempoolError::new(
                        MempoolErrorKind::InvalidScript,
                        format!(
                            "BUG: failed against mandatory script flags but passed standard flags: {err}"
                        ),
                    )
                })?;
            }
        }
        prev_scripts.push(prev_script_pubkey.clone());
        spent_outpoints.push(input.prevout.clone());
    }

    if require_standard {
        enforce_standard_inputs(&tx, &prev_scripts, policy)?;
    }

    if require_standard {
        enforce_standard_outputs(&tx, policy)?;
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
            apply_free_relay_rate_limit(policy.limit_free_relay_kb_per_minute, size)?;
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

    let mut parents: Vec<Hash256> = parents.into_iter().collect();
    parents.sort();
    let was_clear_at_entry = parents.is_empty();

    Ok(MempoolEntry {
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
    })
}

const DEFAULT_LIMIT_FREE_RELAY_KB_PER_MINUTE: u64 = 500;
const DEFAULT_BLOCK_PRIORITY_SIZE: usize = (MAX_BLOCK_SIZE as usize) / 2;
const FREE_TX_SIZE_LIMIT: usize = DEFAULT_BLOCK_PRIORITY_SIZE - 1000;
const ASYNC_RPC_OPERATION_DEFAULT_MINERS_FEE: i64 = 10_000;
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
                Ok(guard) => guard.prevouts_for_tx(&tx),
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

fn apply_free_relay_rate_limit(limit_kb_per_minute: u64, size: usize) -> Result<(), MempoolError> {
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

fn is_dust(value: i64, script_pubkey: &[u8], min_fee_per_kb: i64) -> bool {
    if min_fee_per_kb <= 0 {
        return false;
    }
    if is_unspendable(script_pubkey) {
        return false;
    }
    if value < 0 {
        return true;
    }
    let out_size = 8usize
        .saturating_add(compact_size_len(script_pubkey.len()))
        .saturating_add(script_pubkey.len());
    let spend_size = out_size.saturating_add(148);
    let fee = min_relay_fee_for_size(min_fee_per_kb, spend_size);
    let dust_threshold = fee.saturating_mul(3);
    value < dust_threshold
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
            };
            let _ = mempool.insert(entry);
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

fn is_standard_op_return(script_pubkey: &[u8], max_bytes: usize) -> bool {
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
