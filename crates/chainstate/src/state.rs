use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxd_consensus::constants::{
    max_reorg_depth, COINBASE_MATURITY, FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V1,
    FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V2, FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V3,
    FLUXNODE_CONFIRM_UPDATE_EXPIRATION_HEIGHT_V4, FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_IP_CHANGE_V1,
    FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V1, FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V2,
    FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V3, FLUXNODE_DOS_REMOVE_AMOUNT,
    FLUXNODE_DOS_REMOVE_AMOUNT_V2, FLUXNODE_MIN_CONFIRMATION_DETERMINISTIC,
    FLUXNODE_START_TX_EXPIRATION_HEIGHT, FLUXNODE_START_TX_EXPIRATION_HEIGHT_V2, MAX_BLOCK_SIGOPS,
    MAX_SCRIPT_SIZE, MIN_BLOCK_VERSION, MIN_PON_BLOCK_VERSION,
};
use fluxd_consensus::money::MAX_MONEY;
use fluxd_consensus::upgrades::{current_epoch_branch_id, network_upgrade_active, UpgradeIndex};
use fluxd_consensus::{
    block_subsidy, exchange_fund_amount, fluxnode_collateral_matches_tier, fluxnode_subsidy,
    fluxnode_tier_from_collateral, foundation_fund_amount, is_swap_pool_interval,
    min_dev_fund_amount, swap_pool_amount, ChainParams, ConsensusParams, Hash256,
};
use fluxd_fluxnode::cache::{apply_fluxnode_tx, FluxnodeStartMeta};
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus, KeyId};
use fluxd_primitives::address_to_script_pubkey;
use fluxd_primitives::block::{Block, CompactBlockHeader};
use fluxd_primitives::encoding::{Decodable, DecodeError, Decoder, Encoder};
use fluxd_primitives::hash::hash160;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{
    FluxnodeConfirmTx, FluxnodeDelegates, FluxnodeStartVariantV6, FluxnodeTx, FluxnodeTxV5,
    FluxnodeTxV6, Transaction, TransactionEncodeError,
};
use fluxd_storage::{Column, KeyValueStore, StoreError, WriteBatch, WriteOp};
use rayon::prelude::*;
use sha2::Digest as _;
use sha2::Sha256;

use crate::address_deltas::AddressDeltaIndex;
use crate::address_index::AddressIndex;
use crate::anchors::{AnchorSet, NullifierSet};
use crate::blockindex::{BlockIndexEntry, STATUS_HAVE_DATA, STATUS_HAVE_UNDO};
use crate::filemeta::{
    block_file_info_key, parse_block_file_info_key, parse_undo_file_info_key, undo_file_info_key,
    FlatFileInfo, FLATFILE_INFO_FLAG_PRUNED, META_BLOCK_FILES_LAST_FILE_KEY,
    META_BLOCK_FILES_LAST_LEN_KEY, META_BLOCK_FILES_PRUNED_FILE_KEY, META_UNDO_FILES_LAST_FILE_KEY,
    META_UNDO_FILES_LAST_LEN_KEY, META_UNDO_FILES_PRUNED_FILE_KEY,
};
use crate::flatfiles::{FileLocation, FlatFileError, FlatFileStore};
use crate::index::{
    decode_header_entry, status_with_block, status_with_compact_header, status_with_failed,
    status_with_header, status_without_compact_header, ChainIndex, ChainTip, HeaderEntry,
};
use crate::metrics::{ConnectMetrics, ConnectMetricsDelta};
use crate::shielded::{
    empty_sapling_tree, empty_sprout_tree, sapling_empty_root_hash, sapling_node_from_hash,
    sapling_root_hash, sapling_tree_from_bytes, sapling_tree_to_bytes, sprout_empty_root_hash,
    sprout_root_hash, sprout_tree_from_bytes, sprout_tree_to_bytes, SaplingTree, SproutTree,
};
use crate::spentindex::{SpentIndex, SpentIndexDetails, SpentIndexValue};
use crate::txindex::{TxIndex, TxLocation};
use crate::undo::{BlockUndo, FluxnodeDelegateUndo, FluxnodeUndo, SpentOutput};
use crate::utxo::{outpoint_key_bytes, OutPointKey, UtxoEntry, UtxoSet};
use crate::validation::{validate_block_with_txids, ValidationError, ValidationFlags};
use fluxd_pon::validation as pon_validation;
use fluxd_pow::difficulty::{block_proof, compact_to_u256, HeaderInfo};
use fluxd_pow::validation as pow_validation;
use fluxd_script::interpreter::{
    is_p2sh, is_unspendable, p2sh_sigop_count, script_sigop_count, verify_script_with_precomputed,
    BLOCK_SCRIPT_VERIFY_FLAGS,
};
use fluxd_script::message::{
    recover_signed_message_pubkey_bytes, verify_signed_message, RecoveredPubkey,
};
use fluxd_script::sighash::PrecomputedTransactionData;

struct ScriptCheck {
    tx_index: usize,
    input_index: usize,
    spent_index: usize,
    value: i64,
}

enum FluxnodeSigPubkeys {
    Single(Arc<[u8]>),
    Any(Vec<Arc<[u8]>>),
}

struct FluxnodeSigCheck {
    pubkeys: FluxnodeSigPubkeys,
    signature: Vec<u8>,
    message: Vec<u8>,
    error: &'static str,
}

/// Pre-recovered compact secp256k1 pubkeys for FluxNode transactions in a block.
///
/// Computed statelessly across parallel block verify workers so serial `connect_block`
/// replaces per-block ECDSA recovery with O(1) byte comparison against operator/collateral
/// pubkeys while preserving full cryptographic verification and identical error semantics.
#[derive(Clone, Debug, Default)]
pub struct PreverifiedFluxnodeSigs {
    entries: Vec<(usize, PreverifiedFluxnodeEntry)>,
}

#[derive(Clone, Copy, Debug)]
pub enum PreverifiedFluxnodeEntry {
    Start(Result<RecoveredPubkey, &'static str>),
    Confirm {
        operator: Result<RecoveredPubkey, &'static str>,
        benchmark_verified: Result<(), &'static str>,
    },
}

impl PreverifiedFluxnodeSigs {
    #[inline]
    pub fn get(&self, tx_index: usize) -> Option<&PreverifiedFluxnodeEntry> {
        self.entries
            .binary_search_by_key(&tx_index, |(idx, _)| *idx)
            .ok()
            .map(|pos| &self.entries[pos].1)
    }
}

/// Statelessly pre-recovers all FluxNode START and CONFIRM compact signatures in `block`
/// and verifies CONFIRM benchmark signatures against `benchmarking_public_keys`.
pub fn preverify_block_fluxnode_sigs(
    block: &Block,
    txids: &[Hash256],
    benchmarking_public_keys: &[fluxd_consensus::TimedPublicKey],
) -> PreverifiedFluxnodeSigs {
    if block.transactions.len() != txids.len() {
        return PreverifiedFluxnodeSigs::default();
    }
    let mut entries = Vec::new();
    for (tx_index, tx) in block.transactions.iter().enumerate() {
        let Some(fluxnode) = tx.fluxnode.as_ref() else {
            continue;
        };
        match fluxnode {
            FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => {
                let hex_msg = hash256_to_hex_bytes(&txids[tx_index]);
                let recovered = recover_signed_message_pubkey_bytes(&start.sig, &hex_msg)
                    .map_err(|_| "fluxnode start signature invalid");
                entries.push((tx_index, PreverifiedFluxnodeEntry::Start(recovered)));
            }
            FluxnodeTx::V6(FluxnodeTxV6::Start(start)) => {
                let sig = match &start.variant {
                    FluxnodeStartVariantV6::Normal { sig, .. } => sig,
                    FluxnodeStartVariantV6::P2sh { sig, .. } => sig,
                };
                let hex_msg = hash256_to_hex_bytes(&txids[tx_index]);
                let recovered = recover_signed_message_pubkey_bytes(sig, &hex_msg)
                    .map_err(|_| "fluxnode start signature invalid");
                entries.push((tx_index, PreverifiedFluxnodeEntry::Start(recovered)));
            }
            FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm))
            | FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm)) => {
                if confirm.sig.is_empty() || confirm.benchmark_sig.is_empty() {
                    entries.push((
                        tx_index,
                        PreverifiedFluxnodeEntry::Confirm {
                            operator: Err("fluxnode confirm missing signatures"),
                            benchmark_verified: Err("fluxnode confirm missing signatures"),
                        },
                    ));
                    continue;
                }
                let msg = fluxnode_confirm_message(confirm);
                let operator = recover_signed_message_pubkey_bytes(&confirm.sig, &msg)
                    .map_err(|_| "fluxnode confirm signature invalid");
                let benchmark_verified =
                    match select_timed_pubkey(benchmarking_public_keys, confirm.benchmark_sig_time)
                    {
                        None => Err("fluxnode benchmark key missing"),
                        Some(benchmark_key) => match hex_to_bytes_cached(benchmark_key.key) {
                            None => Err("invalid benchmark pubkey"),
                            Some(benchmark_pubkey) => {
                                let benchmark_msg = fluxnode_benchmark_message(confirm);
                                verify_signed_message(
                                    benchmark_pubkey.as_ref(),
                                    &confirm.benchmark_sig,
                                    &benchmark_msg,
                                )
                                .map_err(|_| "fluxnode benchmark signature invalid")
                            }
                        },
                    };
                entries.push((
                    tx_index,
                    PreverifiedFluxnodeEntry::Confirm {
                        operator,
                        benchmark_verified,
                    },
                ));
            }
        }
    }
    PreverifiedFluxnodeSigs { entries }
}

impl FluxnodeSigCheck {
    fn verify(&self) -> Result<(), &'static str> {
        let recovered = recover_signed_message_pubkey_bytes(&self.signature, &self.message)
            .map_err(|_| self.error)?;
        let recovered = recovered.as_slice();
        match &self.pubkeys {
            FluxnodeSigPubkeys::Single(pubkey) => {
                if !pubkey.is_empty() && pubkey.as_ref() == recovered {
                    Ok(())
                } else {
                    Err(self.error)
                }
            }
            FluxnodeSigPubkeys::Any(pubkeys) => {
                if pubkeys
                    .iter()
                    .any(|pubkey| !pubkey.is_empty() && pubkey.as_ref() == recovered)
                {
                    Ok(())
                } else {
                    Err(self.error)
                }
            }
        }
    }
}

#[derive(Default)]
struct UtxoCacheStats {
    hits: u64,
    misses: u64,
}

#[derive(Clone, Debug)]
struct CreatedUtxo {
    outpoint: OutPoint,
    entry: UtxoEntry,
    address_key: Option<Hash256>,
}

#[derive(Debug)]
pub enum ChainStateError {
    Validation(ValidationError),
    Store(StoreError),
    FlatFile(FlatFileError),
    MissingInput,
    MissingHeader,
    ValueOutOfRange,
    CorruptIndex(&'static str),
    InvalidHeader(&'static str),
}

impl std::fmt::Display for ChainStateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChainStateError::Validation(err) => write!(f, "{err}"),
            ChainStateError::Store(err) => write!(f, "{err}"),
            ChainStateError::FlatFile(err) => write!(f, "{err}"),
            ChainStateError::MissingInput => write!(f, "missing input"),
            ChainStateError::MissingHeader => write!(f, "missing header"),
            ChainStateError::ValueOutOfRange => write!(f, "value out of range"),
            ChainStateError::CorruptIndex(message) => write!(f, "{message}"),
            ChainStateError::InvalidHeader(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for ChainStateError {}

/// Explicit 3-way classification of block validation and connection failures.
///
/// Only [`BlockFailureClass::ConsensusInvalid`] may permanently poison a block hash as
/// `STATUS_FAILED`. Non-hash-committed field rejections and local storage/I/O/parameter
/// failures must never blacklist a valid block hash.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockFailureClass {
    /// Deterministic consensus violation committed to the block header hash.
    ConsensusInvalid,
    /// Rejection caused by malleable or non-hash-committed fields (PoN/emergency signatures,
    /// excluded FluxNode tx signatures, CVE-2012-2459 merkle/tx malleability, or size/count
    /// bounds reachable via tampered non-committed fields).
    NonCommitted,
    /// Local storage, flatfile, I/O, missing-header/index, missing/invalid shielded params,
    /// or context-dependent tip mismatch unrelated to block validity.
    LocalError,
}

impl BlockFailureClass {
    /// Returns `true` ONLY for [`BlockFailureClass::ConsensusInvalid`], which is the sole
    /// failure class permitted to permanently mark a header hash `STATUS_FAILED`.
    #[inline]
    pub const fn is_poisoning(self) -> bool {
        matches!(self, BlockFailureClass::ConsensusInvalid)
    }

    /// Returns `true` when the failure originates from local node state/I/O/configuration
    /// rather than peer-supplied block data.
    #[inline]
    pub const fn is_local(self) -> bool {
        matches!(self, BlockFailureClass::LocalError)
    }
}

impl ChainStateError {
    /// Classifies this error into the explicit 3-way [`BlockFailureClass`]:
    /// - [`BlockFailureClass::LocalError`]: local storage, flatfile, I/O, corrupt/missing index,
    ///   missing/invalid local shielded parameters, or tip-context mismatch.
    /// - [`BlockFailureClass::NonCommitted`]: non-hash-committed signature or malleability
    ///   rejections (PoN/emergency signatures, excluded FluxNode tx signatures, merkle/duplicate
    ///   tx malleability, and size/count rejections reachable via non-committed fields).
    /// - [`BlockFailureClass::ConsensusInvalid`]: deterministic consensus violations committed to
    ///   the block header hash.
    pub fn failure_class(&self) -> BlockFailureClass {
        match self {
            ChainStateError::Store(_)
            | ChainStateError::FlatFile(_)
            | ChainStateError::CorruptIndex(_)
            | ChainStateError::MissingHeader => BlockFailureClass::LocalError,
            ChainStateError::Validation(ValidationError::Shielded(
                fluxd_shielded::ShieldedError::Io(_)
                | fluxd_shielded::ShieldedError::MissingParams(_)
                | fluxd_shielded::ShieldedError::InvalidParams(_)
                | fluxd_shielded::ShieldedError::Download(_),
            )) => BlockFailureClass::LocalError,
            ChainStateError::InvalidHeader(
                "block does not extend best block tip"
                | "block height does not match header index"
                | "missing best block for non-genesis height"
                | "missing best block for disconnect"
                | "block does not match best block tip"
                | "invalid block file location",
            ) => BlockFailureClass::LocalError,
            ChainStateError::Validation(ValidationError::Pon(err))
                if err.is_signature_failure() =>
            {
                BlockFailureClass::NonCommitted
            }
            ChainStateError::Validation(
                ValidationError::MerkleMismatch | ValidationError::DuplicateTransaction,
            ) => BlockFailureClass::NonCommitted,
            // Malleable non-hash-committed fields (PON block_sig, FluxNode tx signatures, or
            // tampered transaction lists checked before merkle verification) can trigger size/count
            // limits without altering the block header hash.
            ChainStateError::Validation(ValidationError::InvalidBlock(
                "block size too large" | "block transaction count too large",
            )) => BlockFailureClass::NonCommitted,
            ChainStateError::Validation(ValidationError::InvalidTransaction(
                "transaction too large",
            )) => BlockFailureClass::NonCommitted,
            // FluxNode transaction signatures are excluded from txid (SER_GETHASH), matching
            // C++ `main.cpp:1792-1796` (`state.SetFluxnodeTxSignatureFailure()`), so a peer
            // sending a bad or stripped signature must not permanently blacklist the block hash.
            ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode start signature invalid"
                | "fluxnode confirm signature invalid"
                | "fluxnode benchmark signature invalid"
                | "fluxnode confirm missing signatures",
            )) => BlockFailureClass::NonCommitted,
            ChainStateError::Validation(_)
            | ChainStateError::MissingInput
            | ChainStateError::ValueOutOfRange
            | ChainStateError::InvalidHeader(_) => BlockFailureClass::ConsensusInvalid,
        }
    }

    /// Returns `true` ONLY when this error is [`BlockFailureClass::ConsensusInvalid`] and
    /// permitted to permanently mark the block header hash as `STATUS_FAILED`.
    #[inline]
    pub fn is_poisoning_block_error(&self) -> bool {
        self.failure_class().is_poisoning()
    }

    /// Returns `true` for any failure that must NOT permanently mark the block hash as
    /// `STATUS_FAILED` (both [`BlockFailureClass::NonCommitted`] and
    /// [`BlockFailureClass::LocalError`]). Always equal to `!self.is_poisoning_block_error()`.
    #[inline]
    pub fn is_non_poisoning_block_error(&self) -> bool {
        !self.failure_class().is_poisoning()
    }
}

impl From<ValidationError> for ChainStateError {
    fn from(err: ValidationError) -> Self {
        ChainStateError::Validation(err)
    }
}

impl From<StoreError> for ChainStateError {
    fn from(err: StoreError) -> Self {
        ChainStateError::Store(err)
    }
}

impl From<FlatFileError> for ChainStateError {
    fn from(err: FlatFileError) -> Self {
        ChainStateError::FlatFile(err)
    }
}

impl From<TransactionEncodeError> for ChainStateError {
    fn from(err: TransactionEncodeError) -> Self {
        ChainStateError::Validation(ValidationError::from(err))
    }
}

impl From<pow_validation::PowError> for ChainStateError {
    fn from(err: pow_validation::PowError) -> Self {
        ChainStateError::Validation(ValidationError::from(err))
    }
}

impl From<pon_validation::PonError> for ChainStateError {
    fn from(err: pon_validation::PonError) -> Self {
        ChainStateError::Validation(ValidationError::from(err))
    }
}

const HEADER_CACHE_CAPACITY: usize = 200_000;
const UTXO_CACHE_CAPACITY: usize = 200_000;
const FLUXNODE_KEY_CACHE_CAPACITY: usize = 50_000;
const MTP_WINDOW_SIZE: usize = 11;

static HEX_BYTES_CACHE: OnceLock<Mutex<HashMap<&'static str, Arc<[u8]>>>> = OnceLock::new();

fn invert_lowest_one(value: i32) -> i32 {
    value & value.saturating_sub(1)
}

pub(crate) fn get_skip_height(height: i32) -> i32 {
    if height < 2 {
        0
    } else if (height & 1) != 0 {
        invert_lowest_one(invert_lowest_one(height - 1)) + 1
    } else {
        invert_lowest_one(height)
    }
}

#[derive(Clone, Copy)]
struct FastKeyHasher(u64);

impl std::hash::Hasher for FastKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        const MUL: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for chunk in chunks {
            let word = u64::from_le_bytes(*chunk);
            h = (h ^ word).wrapping_mul(MUL);
        }
        for &byte in remainder {
            h = (h ^ u64::from(byte)).wrapping_mul(MUL);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.0 = (self.0 ^ u64::from(value)).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

#[derive(Clone, Copy)]
struct FastKeyBuildHasher {
    seed: u64,
}

impl Default for FastKeyBuildHasher {
    fn default() -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(0x9e37_79b9_7f4a_7c15);
        Self {
            seed: hasher.finish(),
        }
    }
}

impl std::hash::BuildHasher for FastKeyBuildHasher {
    type Hasher = FastKeyHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastKeyHasher(self.seed)
    }
}

const LRU_NONE: usize = usize::MAX;

struct LruNode<K, V> {
    key: K,
    value: V,
    prev: usize,
    next: usize,
}

/// Strictly bounded O(1) LRU cache backed by an intrusive doubly-linked slab.
///
/// Unlike stamp-based `VecDeque` queues, removals and accesses never leave
/// dead tombstones behind, keeping memory usage strictly `O(capacity)` across
/// millions of IBD insertions, lookups, and spends.
struct SlabLruCache<K, V> {
    map: HashMap<K, usize, FastKeyBuildHasher>,
    nodes: Vec<Option<LruNode<K, V>>>,
    free_list: Vec<usize>,
    head: usize,
    tail: usize,
    capacity: usize,
    max_capacity: usize,
}

impl<K: Copy + Eq + std::hash::Hash, V> SlabLruCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            map: HashMap::with_hasher(FastKeyBuildHasher::default()),
            nodes: Vec::new(),
            free_list: Vec::new(),
            head: LRU_NONE,
            tail: LRU_NONE,
            capacity,
            max_capacity: capacity,
        }
    }

    #[inline]
    fn unlink(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.nodes[idx].as_mut().expect("lru node present");
            let prev = node.prev;
            let next = node.next;
            node.prev = LRU_NONE;
            node.next = LRU_NONE;
            (prev, next)
        };
        if prev != LRU_NONE {
            if let Some(prev_node) = self.nodes[prev].as_mut() {
                prev_node.next = next;
            }
        } else {
            self.head = next;
        }
        if next != LRU_NONE {
            if let Some(next_node) = self.nodes[next].as_mut() {
                next_node.prev = prev;
            }
        } else {
            self.tail = prev;
        }
    }

    #[inline]
    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let node = self.nodes[idx].as_mut().expect("lru node present");
            node.prev = LRU_NONE;
            node.next = old_head;
        }
        if old_head != LRU_NONE {
            if let Some(head_node) = self.nodes[old_head].as_mut() {
                head_node.prev = idx;
            }
        } else {
            self.tail = idx;
        }
        self.head = idx;
    }

    #[inline]
    fn move_to_front(&mut self, idx: usize) {
        if self.head == idx {
            return;
        }
        self.unlink(idx);
        self.push_front(idx);
    }

    #[inline]
    fn get(&mut self, key: &K) -> Option<&V> {
        if self.capacity == 0 {
            return None;
        }
        let &idx = self.map.get(key)?;
        self.move_to_front(idx);
        self.nodes[idx].as_ref().map(|node| &node.value)
    }

    fn insert(&mut self, key: K, value: V) {
        if self.capacity == 0 {
            return;
        }
        if let Some(&idx) = self.map.get(&key) {
            if let Some(node) = self.nodes[idx].as_mut() {
                node.value = value;
            }
            self.move_to_front(idx);
            return;
        }
        let idx = if self.map.len() >= self.capacity {
            let evict_idx = self.tail;
            debug_assert!(evict_idx != LRU_NONE);
            self.unlink(evict_idx);
            if let Some(old) = self.nodes[evict_idx].take() {
                self.map.remove(&old.key);
            }
            self.nodes[evict_idx] = Some(LruNode {
                key,
                value,
                prev: LRU_NONE,
                next: LRU_NONE,
            });
            evict_idx
        } else if let Some(free_idx) = self.free_list.pop() {
            self.nodes[free_idx] = Some(LruNode {
                key,
                value,
                prev: LRU_NONE,
                next: LRU_NONE,
            });
            free_idx
        } else {
            let new_idx = self.nodes.len();
            self.nodes.push(Some(LruNode {
                key,
                value,
                prev: LRU_NONE,
                next: LRU_NONE,
            }));
            new_idx
        };
        self.push_front(idx);
        self.map.insert(key, idx);
    }

    fn remove(&mut self, key: &K) {
        if let Some(idx) = self.map.remove(key) {
            self.unlink(idx);
            self.nodes[idx] = None;
            self.free_list.push(idx);
        }
    }

    /// Updates the effective cache capacity (clamped to `max_capacity`), evicting
    /// least-recently-used entries beyond the new cap and shrinking backing
    /// allocations (`map`, `nodes`, `free_list`) when over-provisioned.
    fn set_capacity(&mut self, target: usize) -> usize {
        let before = self.map.len();
        let new_cap = target.min(self.max_capacity);
        self.capacity = new_cap;
        if new_cap == 0 {
            if before > 0
                || self.nodes.capacity() > 64
                || self.map.capacity() > 64
                || self.free_list.capacity() > 64
            {
                let max_cap = self.max_capacity;
                *self = Self {
                    map: HashMap::with_hasher(FastKeyBuildHasher::default()),
                    nodes: Vec::new(),
                    free_list: Vec::new(),
                    head: LRU_NONE,
                    tail: LRU_NONE,
                    capacity: 0,
                    max_capacity: max_cap,
                };
            }
            return before;
        }
        let shrink_threshold = new_cap.saturating_mul(2).max(64);
        if before <= new_cap
            && self.nodes.capacity() <= shrink_threshold
            && self.map.capacity() <= shrink_threshold
            && self.free_list.capacity() <= shrink_threshold
        {
            return 0;
        }
        let mut kept: Vec<(K, V)> = Vec::with_capacity(before.min(new_cap));
        let mut cur = self.head;
        while cur != LRU_NONE && kept.len() < new_cap {
            let next = self.nodes[cur].as_ref().map_or(LRU_NONE, |n| n.next);
            if let Some(node) = self.nodes[cur].take() {
                kept.push((node.key, node.value));
            }
            cur = next;
        }
        let evicted = before.saturating_sub(kept.len());
        let max_cap = self.max_capacity;
        *self = Self {
            map: HashMap::with_hasher(FastKeyBuildHasher::default()),
            nodes: Vec::new(),
            free_list: Vec::new(),
            head: LRU_NONE,
            tail: LRU_NONE,
            capacity: new_cap,
            max_capacity: max_cap,
        };
        for (k, v) in kept.into_iter().rev() {
            self.insert(k, v);
        }
        evicted
    }

    /// Restores the effective cache capacity back to its original `max_capacity`.
    fn restore_capacity(&mut self) {
        self.capacity = self.max_capacity;
    }

    /// Retains at most `max_entries` most-recently-used items, lowers the effective
    /// capacity to `max_entries.min(max_capacity)`, and releases excess backing
    /// allocations (`map`, `nodes`, `free_list`) back to the allocator.
    fn trim_to(&mut self, max_entries: usize) -> usize {
        self.set_capacity(max_entries)
    }
}

struct HeaderCache {
    inner: SlabLruCache<Hash256, HeaderEntry>,
}

impl HeaderCache {
    fn new(capacity: usize) -> Self {
        Self {
            inner: SlabLruCache::new(capacity),
        }
    }

    fn get(&mut self, hash: &Hash256) -> Option<HeaderEntry> {
        self.inner.get(hash).cloned()
    }

    fn insert(&mut self, hash: Hash256, entry: HeaderEntry) {
        self.inner.insert(hash, entry);
    }

    fn remove(&mut self, hash: &Hash256) {
        self.inner.remove(hash);
    }

    fn trim_to(&mut self, max_entries: usize) -> usize {
        self.inner.trim_to(max_entries)
    }

    fn restore_capacity(&mut self) {
        self.inner.restore_capacity();
    }
}

struct UtxoCache {
    inner: SlabLruCache<OutPointKey, Box<[u8]>>,
}

impl UtxoCache {
    fn new(capacity: usize) -> Self {
        Self {
            inner: SlabLruCache::new(capacity),
        }
    }

    fn get(&mut self, key: &OutPointKey) -> Option<&[u8]> {
        self.inner.get(key).map(|bytes| bytes.as_ref())
    }

    fn insert(&mut self, key: OutPointKey, bytes: Box<[u8]>) {
        self.inner.insert(key, bytes);
    }

    fn remove(&mut self, key: &OutPointKey) {
        self.inner.remove(key);
    }

    fn trim_to(&mut self, max_entries: usize) -> usize {
        self.inner.trim_to(max_entries)
    }

    fn restore_capacity(&mut self) {
        self.inner.restore_capacity();
    }
}

struct FluxnodeKeyCache {
    inner: SlabLruCache<Hash256, Arc<[u8]>>,
}

impl FluxnodeKeyCache {
    fn new(capacity: usize) -> Self {
        Self {
            inner: SlabLruCache::new(capacity),
        }
    }

    fn get(&mut self, key: &Hash256) -> Option<Arc<[u8]>> {
        self.inner.get(key).map(Arc::clone)
    }

    fn insert(&mut self, key: Hash256, bytes: Arc<[u8]>) {
        self.inner.insert(key, bytes);
    }

    fn remove(&mut self, key: &Hash256) {
        self.inner.remove(key);
    }

    fn trim_to(&mut self, max_entries: usize) -> usize {
        self.inner.trim_to(max_entries)
    }

    fn restore_capacity(&mut self) {
        self.inner.restore_capacity();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FluxnodePaymentMeta {
    tier: u8,
    confirmed_height: u32,
    last_confirmed_height: u32,
    last_paid_height: u32,
    collateral_value: i64,
    operator_pubkey: KeyId,
    collateral_pubkey: Option<KeyId>,
    p2sh_script: Option<KeyId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FluxnodePayeeKey {
    comparator_height: u32,
    has_last_paid: bool,
    hash_le: [u8; 32],
    index: u32,
    outpoint: OutPointKey,
}

impl FluxnodePayeeKey {
    fn from_record(record: &FluxnodeRecord) -> Option<Self> {
        if !(1..=3).contains(&record.tier) {
            return None;
        }
        if record.status != FluxnodeStatus::Confirmed || record.confirmed_height == 0 {
            return None;
        }
        let has_last_paid = record.last_paid_height > 0;
        let comparator_height = if record.last_paid_height > 0 {
            record.last_paid_height
        } else {
            record.confirmed_height
        };
        let hash_le = record.collateral.hash;
        Some(Self {
            comparator_height,
            has_last_paid,
            hash_le,
            index: record.collateral.index,
            outpoint: outpoint_key_bytes(&record.collateral),
        })
    }
}

impl Ord for FluxnodePayeeKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.comparator_height
            .cmp(&other.comparator_height)
            .then_with(|| self.has_last_paid.cmp(&other.has_last_paid))
            .then_with(|| self.hash_le.cmp(&other.hash_le))
            .then_with(|| self.index.cmp(&other.index))
    }
}

impl PartialOrd for FluxnodePayeeKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

struct FluxnodePaymentsCache {
    initialized: bool,
    by_tier: [BTreeSet<FluxnodePayeeKey>; 3],
    key_by_outpoint: HashMap<OutPointKey, FluxnodePayeeKey>,
    meta_by_outpoint: HashMap<OutPointKey, FluxnodePaymentMeta>,
    records_by_outpoint: HashMap<OutPointKey, FluxnodeRecord>,
    started_by_start_height: BTreeSet<(u32, OutPointKey)>,
    dos_by_start_height: BTreeSet<(u32, OutPointKey)>,
    confirmed_by_last_confirm: BTreeSet<(u32, OutPointKey)>,
}

impl FluxnodePaymentsCache {
    fn new() -> Self {
        Self {
            initialized: false,
            by_tier: [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
            key_by_outpoint: HashMap::new(),
            meta_by_outpoint: HashMap::new(),
            records_by_outpoint: HashMap::new(),
            started_by_start_height: BTreeSet::new(),
            dos_by_start_height: BTreeSet::new(),
            confirmed_by_last_confirm: BTreeSet::new(),
        }
    }

    fn reset(&mut self) {
        self.by_tier = [BTreeSet::new(), BTreeSet::new(), BTreeSet::new()];
        self.key_by_outpoint.clear();
        self.meta_by_outpoint.clear();
        self.records_by_outpoint.clear();
        self.started_by_start_height.clear();
        self.dos_by_start_height.clear();
        self.confirmed_by_last_confirm.clear();
        self.initialized = true;
    }

    fn remove_outpoint(&mut self, outpoint: &OutPointKey) {
        if let Some(old_record) = self.records_by_outpoint.remove(outpoint) {
            match old_record.status {
                FluxnodeStatus::Started => {
                    self.started_by_start_height
                        .remove(&(old_record.start_height, *outpoint));
                }
                FluxnodeStatus::DosProtection => {
                    self.dos_by_start_height
                        .remove(&(old_record.start_height, *outpoint));
                }
                FluxnodeStatus::Confirmed => {
                    self.confirmed_by_last_confirm
                        .remove(&(old_record.last_confirmed_height, *outpoint));
                }
            }
        }
        let old_meta = self.meta_by_outpoint.remove(outpoint);
        let old_key = self.key_by_outpoint.remove(outpoint);
        let Some(old_meta) = old_meta else {
            return;
        };
        let Some(old_key) = old_key else {
            return;
        };
        if !(1..=3).contains(&old_meta.tier) {
            return;
        }
        self.by_tier[(old_meta.tier - 1) as usize].remove(&old_key);
    }

    fn upsert_record(&mut self, record: &FluxnodeRecord) {
        let outpoint = outpoint_key_bytes(&record.collateral);
        if self.records_by_outpoint.contains_key(&outpoint)
            || self.meta_by_outpoint.contains_key(&outpoint)
        {
            self.remove_outpoint(&outpoint);
        }

        self.records_by_outpoint.insert(outpoint, record.clone());
        match record.status {
            FluxnodeStatus::Started => {
                self.started_by_start_height
                    .insert((record.start_height, outpoint));
            }
            FluxnodeStatus::DosProtection => {
                self.dos_by_start_height
                    .insert((record.start_height, outpoint));
            }
            FluxnodeStatus::Confirmed => {
                self.confirmed_by_last_confirm
                    .insert((record.last_confirmed_height, outpoint));
            }
        }

        let Some(key) = FluxnodePayeeKey::from_record(record) else {
            return;
        };
        let tier = record.tier;
        let meta = FluxnodePaymentMeta {
            tier,
            confirmed_height: record.confirmed_height,
            last_confirmed_height: record.last_confirmed_height,
            last_paid_height: record.last_paid_height,
            collateral_value: record.collateral_value,
            operator_pubkey: record.operator_pubkey,
            collateral_pubkey: record.collateral_pubkey,
            p2sh_script: record.p2sh_script,
        };
        self.by_tier[(tier - 1) as usize].insert(key);
        self.key_by_outpoint.insert(outpoint, key);
        self.meta_by_outpoint.insert(outpoint, meta);
    }
}

#[derive(Clone, Debug)]
struct FluxnodePayout {
    tier: u8,
    outpoint: OutPoint,
    script_pubkey: Vec<u8>,
    amount: i64,
}

#[derive(Clone, Copy, Debug)]
enum FlatFileKind {
    Blocks,
    Undo,
}

#[derive(Clone, Copy, Debug)]
struct TrackedFlatFile {
    file_id: u32,
    info: FlatFileInfo,
}

#[derive(Default)]
struct FlatFileMetaCache {
    blocks: Option<TrackedFlatFile>,
    undo: Option<TrackedFlatFile>,
    blocks_high: Option<Option<(u32, u64)>>,
    undo_high: Option<Option<(u32, u64)>>,
}

struct DifficultyWindow {
    tip_hash: Hash256,
    window: VecDeque<HeaderInfo>,
    window_len: usize,
}

struct MtpWindow {
    tip_hash: Hash256,
    window: VecDeque<HeaderInfo>,
}

#[derive(Default)]
pub struct HeaderValidationCache {
    difficulty_window: Option<DifficultyWindow>,
    mtp_window: Option<MtpWindow>,
}

impl DifficultyWindow {
    fn bootstrap<S: KeyValueStore>(
        state: &ChainState<S>,
        tip_hash: Hash256,
        params: &ConsensusParams,
        pending: Option<&HashMap<Hash256, HeaderEntry>>,
    ) -> Option<Self> {
        let lwma_window = params.zawy_lwma_averaging_window.saturating_add(1);
        let window_len = params.digishield_averaging_window.max(lwma_window) as usize;
        if window_len == 0 {
            return None;
        }
        let chain = collect_headers(state, &tip_hash, window_len, pending).ok()?;
        if chain.is_empty() {
            return None;
        }
        Some(Self {
            tip_hash,
            window: VecDeque::from(chain),
            window_len,
        })
    }

    fn expected_bits(
        &mut self,
        next_time: i64,
        params: &ConsensusParams,
    ) -> Result<u32, ChainStateError> {
        let window = self.window.make_contiguous();
        fluxd_pow::difficulty::get_next_work_required(window, Some(next_time), params)
            .map_err(|_| ChainStateError::InvalidHeader("difficulty calculation failed"))
    }

    fn advance(&mut self, hash: Hash256, height: i32, time: u32, bits: u32) {
        self.tip_hash = hash;
        self.window.push_back(HeaderInfo {
            height: height as i64,
            time: time as i64,
            bits,
        });
        while self.window.len() > self.window_len {
            self.window.pop_front();
        }
    }
}

impl MtpWindow {
    fn bootstrap<S: KeyValueStore>(
        state: &ChainState<S>,
        tip_hash: Hash256,
        pending: Option<&HashMap<Hash256, HeaderEntry>>,
    ) -> Option<Self> {
        let chain = collect_headers(state, &tip_hash, MTP_WINDOW_SIZE, pending).ok()?;
        if chain.is_empty() {
            return None;
        }
        Some(Self {
            tip_hash,
            window: VecDeque::from(chain),
        })
    }

    fn median_time_past(&self) -> i64 {
        let mut times: Vec<i64> = self.window.iter().map(|header| header.time).collect();
        times.sort_unstable();
        times[times.len() / 2]
    }

    fn advance(&mut self, hash: Hash256, height: i32, time: u32, bits: u32) {
        self.tip_hash = hash;
        self.window.push_back(HeaderInfo {
            height: height as i64,
            time: time as i64,
            bits,
        });
        while self.window.len() > MTP_WINDOW_SIZE {
            self.window.pop_front();
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ChainStateOptions {
    pub store_block_headers: bool,
    pub index_tx: bool,
    pub index_spent: bool,
    pub index_address: bool,
    pub index_timestamp: bool,
    pub block_filter_index: bool,
    pub prune_blocks: bool,
    pub prune_undo: bool,
}

impl ChainStateOptions {
    /// Standard full-node storage options matching C++ `fluxd` defaults:
    /// keeps full block flatfiles (`data*.dat`) and headers, prunes dead historical
    /// undo flatfiles (`undo*.dat`) past the reorg window, and leaves heavy Insight
    /// explorer secondary indexes (`txindex`, `spentindex`, `addressindex`,
    /// `timestampindex`) and BIP 157/158 compact block filters (`block_filter_index`)
    /// disabled until opted in via `--explorer` / `--txindex` / `--blockfilterindex`.
    pub const fn standard() -> Self {
        Self {
            store_block_headers: true,
            index_tx: false,
            index_spent: false,
            index_address: false,
            index_timestamp: false,
            block_filter_index: false,
            prune_blocks: false,
            prune_undo: true,
        }
    }

    pub const fn full() -> Self {
        Self {
            store_block_headers: true,
            index_tx: true,
            index_spent: true,
            index_address: true,
            index_timestamp: true,
            block_filter_index: false,
            prune_blocks: false,
            prune_undo: true,
        }
    }

    pub const fn lite() -> Self {
        Self {
            // Headers remain available to RPC and synchronizing peers after body pruning.
            store_block_headers: true,
            index_tx: false,
            index_spent: false,
            index_address: false,
            index_timestamp: false,
            block_filter_index: false,
            prune_blocks: true,
            prune_undo: true,
        }
    }
}

impl Default for ChainStateOptions {
    fn default() -> Self {
        Self::full()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FlatFileRecoveryStats {
    pub block_files_recovered: usize,
    pub undo_files_recovered: usize,
}

pub struct ChainState<S> {
    store: Arc<S>,
    utxos: UtxoSet<Arc<S>>,
    anchors_sprout: AnchorSet<Arc<S>>,
    anchors_sapling: AnchorSet<Arc<S>>,
    nullifiers_sprout: NullifierSet<Arc<S>>,
    nullifiers_sapling: NullifierSet<Arc<S>>,
    address_index: AddressIndex<Arc<S>>,
    address_deltas: AddressDeltaIndex<Arc<S>>,
    tx_index: TxIndex<Arc<S>>,
    spent_index: SpentIndex<Arc<S>>,
    index: ChainIndex<S>,
    blocks: FlatFileStore,
    undo: FlatFileStore,
    header_cache: Mutex<HeaderCache>,
    utxo_cache: Mutex<UtxoCache>,
    fluxnode_key_cache: Mutex<FluxnodeKeyCache>,
    shielded_cache: Mutex<Option<ShieldedTreesCache>>,
    file_meta: Mutex<FlatFileMetaCache>,
    fluxnode_payments: Mutex<FluxnodePaymentsCache>,
    utxo_stats_cache: Mutex<Option<Option<UtxoStats>>>,
    value_pools_cache: Mutex<Option<Option<ValuePools>>>,
    has_unconnected_blocks: AtomicBool,
    options: ChainStateOptions,
}

impl<S: KeyValueStore> ChainState<S> {
    pub fn new(store: Arc<S>, blocks: FlatFileStore, undo: FlatFileStore) -> Self {
        Self::new_with_utxo_cache_capacity_and_options(
            store,
            blocks,
            undo,
            UTXO_CACHE_CAPACITY,
            ChainStateOptions::default(),
        )
    }

    pub fn new_with_utxo_cache_capacity(
        store: Arc<S>,
        blocks: FlatFileStore,
        undo: FlatFileStore,
        utxo_cache_capacity: usize,
    ) -> Self {
        Self::new_with_utxo_cache_capacity_and_options(
            store,
            blocks,
            undo,
            utxo_cache_capacity,
            ChainStateOptions::default(),
        )
    }

    pub fn new_with_utxo_cache_capacity_and_options(
        store: Arc<S>,
        blocks: FlatFileStore,
        undo: FlatFileStore,
        utxo_cache_capacity: usize,
        options: ChainStateOptions,
    ) -> Self {
        let has_unconnected_blocks = store
            .has_prefix(Column::UnconnectedBlock, &[])
            .unwrap_or(true);
        Self {
            utxos: UtxoSet::new(Arc::clone(&store)),
            anchors_sprout: AnchorSet::new(Arc::clone(&store), Column::AnchorSprout),
            anchors_sapling: AnchorSet::new(Arc::clone(&store), Column::AnchorSapling),
            nullifiers_sprout: NullifierSet::new(Arc::clone(&store), Column::NullifierSprout),
            nullifiers_sapling: NullifierSet::new(Arc::clone(&store), Column::NullifierSapling),
            address_index: AddressIndex::new(Arc::clone(&store)),
            address_deltas: AddressDeltaIndex::new(Arc::clone(&store)),
            tx_index: TxIndex::new(Arc::clone(&store)),
            spent_index: SpentIndex::new(Arc::clone(&store)),
            index: ChainIndex::new(Arc::clone(&store)),
            store,
            blocks,
            undo,
            header_cache: Mutex::new(HeaderCache::new(HEADER_CACHE_CAPACITY)),
            utxo_cache: Mutex::new(UtxoCache::new(utxo_cache_capacity)),
            fluxnode_key_cache: Mutex::new(FluxnodeKeyCache::new(FLUXNODE_KEY_CACHE_CAPACITY)),
            shielded_cache: Mutex::new(None),
            file_meta: Mutex::new(FlatFileMetaCache::default()),
            fluxnode_payments: Mutex::new(FluxnodePaymentsCache::new()),
            utxo_stats_cache: Mutex::new(None),
            value_pools_cache: Mutex::new(None),
            has_unconnected_blocks: AtomicBool::new(has_unconnected_blocks),
            options,
        }
    }

    /// Toggles per-append `fdatasync` on block and undo flatfiles.
    ///
    /// During high-throughput IBD batches, callers can disable per-append sync and flush
    /// once per batch via [`ChainState::sync`], then re-enable it when near tip.
    pub fn set_flatfile_sync_on_append(&self, enabled: bool) {
        self.blocks.set_sync_on_append(enabled);
        self.undo.set_sync_on_append(enabled);
    }

    pub fn flatfile_sync_on_append(&self) -> bool {
        self.blocks.sync_on_append() && self.undo.sync_on_append()
    }

    pub fn best_header(&self) -> Result<Option<ChainTip>, ChainStateError> {
        Ok(self.index.best_header()?)
    }

    pub fn best_block(&self) -> Result<Option<ChainTip>, ChainStateError> {
        Ok(self.index.best_block()?)
    }

    pub fn options(&self) -> ChainStateOptions {
        self.options
    }

    pub fn store(&self) -> &S {
        self.store.as_ref()
    }

    pub fn header_entry(
        &self,
        hash: &fluxd_consensus::Hash256,
    ) -> Result<Option<HeaderEntry>, ChainStateError> {
        if let Ok(mut cache) = self.header_cache.lock() {
            if let Some(entry) = cache.get(hash) {
                return Ok(Some(entry));
            }
        }
        let entry = self.index.get_header(hash)?;
        if let Some(entry) = entry.clone() {
            if let Ok(mut cache) = self.header_cache.lock() {
                cache.insert(*hash, entry);
            }
        }
        Ok(entry)
    }

    pub fn mark_header_failed(
        &self,
        batch: &mut WriteBatch,
        hash: &fluxd_consensus::Hash256,
    ) -> Result<(), ChainStateError> {
        let Some(mut entry) = self.header_entry(hash)? else {
            return Ok(());
        };
        if entry.is_failed() {
            return Ok(());
        }
        entry.status = status_with_failed(entry.status);
        self.index.put_header(batch, hash, &entry);
        if let Ok(mut cache) = self.header_cache.lock() {
            cache.insert(*hash, entry);
        }
        Ok(())
    }

    /// Clears the validation-failure flag on `hash`, all failed ancestors back to genesis,
    /// and all failed descendants in `Column::HeaderIndex` (updating the in-memory header
    /// cache and promoting `best_header` if a reconsidered branch has strictly more chainwork).
    ///
    /// Returns `Ok(true)` if at least one failed header entry was cleared, or `Ok(false)` if
    /// `hash` is unknown or neither `hash`, any ancestor, nor any descendant was marked failed.
    pub fn reconsider_block(&self, hash: &Hash256) -> Result<bool, ChainStateError> {
        let Some(mut target) = self.header_entry(hash)? else {
            return Ok(false);
        };
        let target_height = target.height;
        let failed_mask = status_with_failed(0);

        let mut to_clear: Vec<(Hash256, HeaderEntry)> = Vec::new();
        if target.is_failed() {
            target.status &= !failed_mask;
            to_clear.push((*hash, target.clone()));
        }

        // Walk `prev_hash` ancestors from `target` back to genesis, collecting and clearing
        // the failed flag on every failed ancestor (matching C++ `ReconsiderBlock`).
        let mut chain_complete = true;
        let mut cursor_hash = target.prev_hash;
        let mut cursor_child_height = target.height;
        while cursor_hash != [0u8; 32] {
            let Some(mut ancestor) = self.header_entry(&cursor_hash)? else {
                chain_complete = false;
                break;
            };
            if ancestor.height >= cursor_child_height {
                chain_complete = false;
                break;
            }
            let next_prev = ancestor.prev_hash;
            cursor_child_height = ancestor.height;
            if ancestor.is_failed() {
                ancestor.status &= !failed_mask;
                to_clear.push((cursor_hash, ancestor));
            }
            cursor_hash = next_prev;
        }

        // Collect failed headers strictly above `target_height` (to clear) AND only those
        // unfailed headers above `target_height` whose chainwork strictly beats current `best`
        // so memory stays bounded even on full 3.2M-header mainnet chains.
        let mut best = self.index.best_header()?.map(|tip| {
            (
                tip.hash,
                primitive_types::U256::from_big_endian(&tip.chainwork),
            )
        });
        let initial_best_work = best.map(|(_, w)| w);
        let mut failed_above: Vec<(Hash256, HeaderEntry)> = Vec::new();
        let mut unfailed_above: Vec<(Hash256, HeaderEntry)> = Vec::new();
        self.for_each_header(|cand_hash, cand_entry| {
            if cand_entry.height > target_height {
                if cand_entry.is_failed() {
                    failed_above.push((cand_hash, cand_entry));
                } else if initial_best_work
                    .map(|w| cand_entry.chainwork_value() > w)
                    .unwrap_or(true)
                {
                    unfailed_above.push((cand_hash, cand_entry));
                }
            }
            Ok(())
        })?;

        for (cand_hash, mut cand_entry) in failed_above {
            if self.header_ancestor_hash(&cand_hash, target_height)? == Some(*hash) {
                cand_entry.status &= !failed_mask;
                to_clear.push((cand_hash, cand_entry));
            }
        }

        if to_clear.is_empty() {
            return Ok(false);
        }

        let mut batch = WriteBatch::new();
        for (entry_hash, entry) in &to_clear {
            self.index.put_header(&mut batch, entry_hash, entry);
        }
        if chain_complete {
            // Every failed ancestor back to genesis and every failed descendant of `target`
            // has been cleared in this batch, so the reconsidered branch has no remaining
            // failed ancestors. Promote `best_header` to the highest-work entry among `target`,
            // `to_clear`, and any unfailed descendants of `target`.
            let mut promoted: Option<(Hash256, primitive_types::U256)> = None;
            for (entry_hash, entry) in
                std::iter::once((hash, &target)).chain(to_clear.iter().map(|(h, e)| (h, e)))
            {
                let work = entry.chainwork_value();
                let should_promote = match best {
                    Some((_, best_work)) => work > best_work,
                    None => true,
                };
                if should_promote {
                    best = Some((*entry_hash, work));
                    promoted = Some((*entry_hash, work));
                }
            }
            // Also check unfailed headers strictly above `target_height` that beat current `best`.
            unfailed_above.sort_by_key(|a| std::cmp::Reverse(a.1.chainwork_value()));
            for (cand_hash, cand_entry) in unfailed_above {
                let work = cand_entry.chainwork_value();
                if best.is_some_and(|(_, best_work)| work <= best_work) {
                    break;
                }
                if self.header_ancestor_hash(&cand_hash, target_height)? == Some(*hash) {
                    promoted = Some((cand_hash, work));
                    break;
                }
            }
            if let Some((best_hash, _)) = promoted {
                self.index.set_best_header(&mut batch, &best_hash);
            }
        }
        self.commit_batch(batch)?;
        Ok(true)
    }

    pub fn header_ancestor_hash(
        &self,
        hash: &fluxd_consensus::Hash256,
        target_height: i32,
    ) -> Result<Option<fluxd_consensus::Hash256>, ChainStateError> {
        if target_height < 0 {
            return Ok(None);
        }
        let Some(mut entry) = self.header_entry(hash)? else {
            return Ok(None);
        };
        let mut current_hash = *hash;
        let mut current_height = entry.height;
        if target_height > current_height {
            return Ok(None);
        }

        while current_height > target_height {
            let skip_height = get_skip_height(current_height);
            let try_skip = entry.skip_hash != [0u8; 32]
                && entry.skip_hash != current_hash
                && skip_height >= target_height
                && skip_height < current_height;
            if try_skip {
                if let Some(skip_entry) = self.header_entry(&entry.skip_hash)? {
                    if skip_entry.height == skip_height && skip_entry.height < current_height {
                        current_hash = entry.skip_hash;
                        entry = skip_entry;
                        current_height = entry.height;
                        continue;
                    }
                }
            }
            if entry.prev_hash == [0u8; 32] || entry.prev_hash == current_hash {
                return Err(ChainStateError::CorruptIndex(
                    "malformed header ancestor pointer",
                ));
            }
            let Some(prev_entry) = self.header_entry(&entry.prev_hash)? else {
                return Ok(None);
            };
            if prev_entry.height != current_height - 1 {
                return Err(ChainStateError::CorruptIndex(
                    "non-descending header ancestor height",
                ));
            }
            current_hash = entry.prev_hash;
            entry = prev_entry;
            current_height = entry.height;
        }

        Ok(Some(current_hash))
    }

    /// Returns `true` if `(hash, height)` is a verified ancestor of the highest
    /// hardcoded consensus checkpoint currently present in our header index,
    /// matching C++ `fluxd` `ConnectBlock`'s `fExpensiveChecks` gate
    /// (`src/main.cpp:3796-3803` + `src/checkpoints.cpp:67-80`).
    pub fn is_checkpoint_ancestor(
        &self,
        hash: &Hash256,
        height: i32,
        consensus: &ConsensusParams,
    ) -> Result<bool, ChainStateError> {
        if height < 0 || consensus.checkpoints.is_empty() {
            return Ok(false);
        }
        let mut last_cp: Option<(i32, Hash256)> = None;
        for cp in consensus.checkpoints.iter().rev() {
            if let Some(entry) = self.header_entry(&cp.hash)? {
                if entry.height == cp.height {
                    last_cp = Some((cp.height, cp.hash));
                    break;
                }
            }
        }
        let Some((cp_height, cp_hash)) = last_cp else {
            return Ok(false);
        };
        if height > cp_height {
            return Ok(false);
        }
        if height == cp_height {
            return Ok(*hash == cp_hash);
        }
        Ok(self.header_ancestor_hash(&cp_hash, height)? == Some(*hash))
    }

    pub fn insert_header(
        &self,
        header: &fluxd_primitives::block::BlockHeader,
        params: &ConsensusParams,
        batch: &mut WriteBatch,
    ) -> Result<HeaderEntry, ChainStateError> {
        let mut pending = HashMap::new();
        let mut best = self.index.best_header()?.map(|tip| {
            (
                tip.hash,
                primitive_types::U256::from_big_endian(&tip.chainwork),
            )
        });
        let reorg_guard = self.reorg_guard_snapshot(params)?;
        let mut difficulty_window = None;
        let mut mtp_window = None;
        self.insert_header_with_pending(
            header,
            params,
            batch,
            &mut pending,
            &mut best,
            true,
            reorg_guard,
            &mut difficulty_window,
            &mut mtp_window,
        )
    }

    fn reorg_guard_snapshot(
        &self,
        params: &ConsensusParams,
    ) -> Result<Option<(i32, Option<i32>)>, ChainStateError> {
        let Some(best_block) = self.index.best_block()? else {
            return Ok(None);
        };
        let last_cp = last_checkpoint_on_chain(self, params, best_block.height).map(|cp| cp.height);
        Ok(Some((best_block.height, last_cp)))
    }

    fn resolve_skip_hash(
        &self,
        prev_hash: Hash256,
        height: i32,
        pending: Option<&HashMap<Hash256, HeaderEntry>>,
    ) -> Result<Hash256, ChainStateError> {
        if height <= 0 {
            return Ok([0u8; 32]);
        }
        let skip_height = get_skip_height(height);
        let mut cur_hash = prev_hash;
        let mut cur_height = height;
        while let Some(map) = pending {
            let Some(ent) = map.get(&cur_hash) else {
                break;
            };
            if ent.height >= cur_height {
                return Err(ChainStateError::CorruptIndex(
                    "non-descending pending header skip pointer",
                ));
            }
            cur_height = ent.height;
            if ent.height == skip_height {
                return Ok(cur_hash);
            }
            if ent.height < skip_height {
                break;
            }
            let next_skip_h = get_skip_height(ent.height);
            if ent.skip_hash != [0u8; 32]
                && ent.skip_hash != cur_hash
                && next_skip_h >= skip_height
                && next_skip_h < ent.height
                && map
                    .get(&ent.skip_hash)
                    .is_none_or(|target| target.height == next_skip_h)
            {
                cur_hash = ent.skip_hash;
            } else if ent.prev_hash != [0u8; 32] && ent.prev_hash != cur_hash {
                cur_hash = ent.prev_hash;
            } else {
                return Err(ChainStateError::CorruptIndex(
                    "malformed pending header skip pointer",
                ));
            }
        }
        Ok(self
            .header_ancestor_hash(&cur_hash, skip_height)?
            .unwrap_or([0u8; 32]))
    }

    pub fn insert_headers_batch(
        &self,
        headers: &[fluxd_primitives::block::BlockHeader],
        params: &ConsensusParams,
        batch: &mut WriteBatch,
    ) -> Result<Vec<(Hash256, HeaderEntry)>, ChainStateError> {
        self.insert_headers_batch_with_pow(headers, params, batch, true)
    }

    /// Highest checkpoint height defined in `params.checkpoints` (0 if none).
    pub fn latest_checkpoint_height(params: &ConsensusParams) -> i32 {
        params
            .checkpoints
            .iter()
            .map(|cp| cp.height)
            .max()
            .unwrap_or(0)
    }

    /// Validates a contiguous sequence of checkpointed `CompactBlockHeader`s against
    /// `pending` + persistent headers without Equihash PoW verification.
    ///
    /// Rejects PoW compact headers above `latest_checkpoint_height(params)`, forks off
    /// the active header chain, invalid/unexpected difficulty bits, bad timestamps, and
    /// chainwork overflows, while validating straddling PON compact headers (which carry
    /// the complete `BlockHeader` verbatim) through full consensus header validation.
    pub fn validate_compact_headers_batch(
        &self,
        headers: &[CompactBlockHeader],
        params: &ConsensusParams,
        pending: &mut HashMap<Hash256, HeaderEntry>,
    ) -> Result<Vec<(Hash256, HeaderEntry)>, ChainStateError> {
        if headers.is_empty() {
            return Ok(Vec::new());
        }
        for pair in headers.windows(2) {
            if pair[1].header.prev_block != pair[0].block_hash() {
                return Err(ChainStateError::InvalidHeader(
                    "non-contiguous compact headers",
                ));
            }
        }
        let latest_cp = Self::latest_checkpoint_height(params);
        let mut active_tip = self.index.best_header()?.map(|tip| (tip.hash, tip.height));
        for (h, entry) in pending.iter() {
            if active_tip.is_none_or(|(_, tip_h)| entry.height > tip_h) {
                active_tip = Some((*h, entry.height));
            }
        }
        let mut reorg_guard = None;
        let mut difficulty_window: Option<DifficultyWindow> = None;
        let mut mtp_window: Option<MtpWindow> = None;
        let mut results = Vec::with_capacity(headers.len());
        let mut previous_pending: Vec<(Hash256, Option<HeaderEntry>)> =
            Vec::with_capacity(headers.len());
        let mut replaced_blockless_compact = false;
        let res = (|| -> Result<Vec<(Hash256, HeaderEntry)>, ChainStateError> {
            for compact in headers {
                let hash = compact.block_hash();
                if let Some(existing) = pending.get(&hash) {
                    if existing.is_failed() {
                        return Err(ChainStateError::InvalidHeader(
                            "header previously marked invalid",
                        ));
                    }
                    if existing.prev_hash != compact.header.prev_block {
                        return Err(ChainStateError::InvalidHeader(
                            "compact header conflicts with existing parent",
                        ));
                    }
                    if active_tip.is_none_or(|(_, tip_h)| existing.height > tip_h) {
                        active_tip = Some((hash, existing.height));
                    }
                    results.push((hash, existing.clone()));
                    continue;
                }
                if let Some(existing) = self.header_entry(&hash)? {
                    if existing.is_failed() {
                        return Err(ChainStateError::InvalidHeader(
                            "header previously marked invalid",
                        ));
                    }
                    let can_replace_blockless = existing.is_compact_header()
                        && !existing.has_block()
                        && (existing.prev_hash != compact.header.prev_block
                            || replaced_blockless_compact);
                    if !can_replace_blockless {
                        if existing.prev_hash != compact.header.prev_block {
                            return Err(ChainStateError::InvalidHeader(
                                "compact header conflicts with existing parent",
                            ));
                        }
                        let prev = pending.insert(hash, existing.clone());
                        previous_pending.push((hash, prev));
                        if active_tip.is_none_or(|(_, tip_h)| existing.height > tip_h) {
                            active_tip = Some((hash, existing.height));
                        }
                        results.push((hash, existing));
                        continue;
                    }
                    replaced_blockless_compact = true;
                }

                let next_height = if compact.header.prev_block == [0u8; 32]
                    && hash == params.hash_genesis_block
                {
                    0
                } else {
                    let prev_entry =
                        header_entry_with_pending(self, Some(pending), &compact.header.prev_block)?
                            .ok_or(ChainStateError::MissingHeader)?;
                    if prev_entry.is_failed() {
                        return Err(ChainStateError::InvalidHeader(
                            "parent header marked invalid",
                        ));
                    }
                    prev_entry.height + 1
                };

                if next_height > latest_cp || (next_height == latest_cp && compact.header.is_pon())
                {
                    if !compact.header.is_pon() {
                        return Err(ChainStateError::InvalidHeader(
                            "cmpheaders sent for non-checkpointed block",
                        ));
                    }
                    let guard = match reorg_guard {
                        Some(g) => g,
                        None => {
                            let g = self.reorg_guard_snapshot(params)?;
                            reorg_guard = Some(g);
                            g
                        }
                    };
                    let (full_hash, entry) = self.validate_header_with_pending(
                        &compact.header,
                        params,
                        pending,
                        true,
                        guard,
                        &mut difficulty_window,
                        &mut mtp_window,
                    )?;
                    previous_pending.push((full_hash, None));
                    if active_tip.is_none_or(|(_, tip_h)| entry.height > tip_h) {
                        active_tip = Some((full_hash, entry.height));
                    }
                    results.push((full_hash, entry));
                    continue;
                }

                let entry = self.build_compact_header_entry(
                    compact,
                    params,
                    latest_cp,
                    Some(pending),
                    active_tip,
                    &mut difficulty_window,
                    &mut mtp_window,
                )?;
                let prev = pending.insert(hash, entry.clone());
                previous_pending.push((hash, prev));
                if active_tip.is_none_or(|(_, tip_h)| entry.height > tip_h) {
                    active_tip = Some((hash, entry.height));
                }
                results.push((hash, entry));
            }
            Ok(results)
        })();

        if res.is_err() {
            for (key, prev) in previous_pending.into_iter().rev() {
                match prev {
                    Some(entry) => {
                        pending.insert(key, entry);
                    }
                    None => {
                        pending.remove(&key);
                    }
                }
            }
        }
        res
    }

    /// Inserts a contiguous batch of checkpoint-anchored `CompactBlockHeader`s into `batch`.
    ///
    /// Rejects any PoW compact header above `latest_checkpoint_height(params)` and refuses
    /// to persist or advance `best_header` for unanchored pre-checkpoint PoW compact headers
    /// that do not reach and match a hardcoded checkpoint hash in `params.checkpoints`.
    ///
    /// Note: C++ `fluxd` v9.1.0 (`main.cpp:7609-7631`) initiates a 2,000-header `cmpheaders`
    /// batch whenever `start_height < latest_checkpoint` without clamping at `latest_checkpoint`,
    /// causing a batch starting at e.g. 2,028,001 to straddle the 2,029,000 PON checkpoint.
    /// Because PON `CCompactBlockHeader` carries the complete `BlockHeader` verbatim (no
    /// omitted Equihash solution), PON headers at or above `latest_checkpoint` are routed
    /// through full consensus header validation.
    pub fn insert_compact_headers_batch(
        &self,
        headers: &[CompactBlockHeader],
        params: &ConsensusParams,
        batch: &mut WriteBatch,
    ) -> Result<Vec<(Hash256, HeaderEntry)>, ChainStateError> {
        if headers.is_empty() {
            return Ok(Vec::new());
        }
        for pair in headers.windows(2) {
            if pair[1].header.prev_block != pair[0].block_hash() {
                return Err(ChainStateError::InvalidHeader(
                    "non-contiguous compact headers",
                ));
            }
        }
        let latest_cp = Self::latest_checkpoint_height(params);
        let mut pending: HashMap<Hash256, HeaderEntry> = HashMap::with_capacity(headers.len());
        let mut best = self.index.best_header()?.map(|tip| {
            (
                tip.hash,
                primitive_types::U256::from_big_endian(&tip.chainwork),
            )
        });
        let mut active_tip = self.index.best_header()?.map(|tip| (tip.hash, tip.height));
        let mut reorg_guard = None;
        let mut difficulty_window: Option<DifficultyWindow> = None;
        let mut mtp_window: Option<MtpWindow> = None;
        let mut results = Vec::with_capacity(headers.len());
        let mut staged_writes: Vec<(Hash256, HeaderEntry, Option<Vec<u8>>)> =
            Vec::with_capacity(headers.len());
        let mut last_new_pow_idx: Option<usize> = None;
        let mut last_checkpoint_idx: Option<usize> = None;
        let mut replaced_blockless_compact = false;

        for (idx, compact) in headers.iter().enumerate() {
            let hash = compact.block_hash();
            if let Some(existing) = pending.get(&hash) {
                if existing.is_failed() {
                    return Err(ChainStateError::InvalidHeader(
                        "header previously marked invalid",
                    ));
                }
                if existing.prev_hash != compact.header.prev_block {
                    return Err(ChainStateError::InvalidHeader(
                        "compact header conflicts with existing parent",
                    ));
                }
                if params
                    .checkpoints
                    .iter()
                    .any(|cp| cp.height == existing.height && cp.hash == hash)
                {
                    last_checkpoint_idx = Some(idx);
                }
                if active_tip.is_none_or(|(_, tip_h)| existing.height > tip_h) {
                    active_tip = Some((hash, existing.height));
                }
                results.push((hash, existing.clone()));
                continue;
            }
            if let Some(existing) = self.header_entry(&hash)? {
                if existing.is_failed() {
                    return Err(ChainStateError::InvalidHeader(
                        "header previously marked invalid",
                    ));
                }
                let can_replace_blockless = existing.is_compact_header()
                    && !existing.has_block()
                    && (existing.prev_hash != compact.header.prev_block
                        || replaced_blockless_compact);
                if !can_replace_blockless {
                    if existing.prev_hash != compact.header.prev_block {
                        return Err(ChainStateError::InvalidHeader(
                            "compact header conflicts with existing parent",
                        ));
                    }
                    if params
                        .checkpoints
                        .iter()
                        .any(|cp| cp.height == existing.height && cp.hash == hash)
                    {
                        last_checkpoint_idx = Some(idx);
                    }
                    if active_tip.is_none_or(|(_, tip_h)| existing.height > tip_h) {
                        active_tip = Some((hash, existing.height));
                    }
                    pending.insert(hash, existing.clone());
                    results.push((hash, existing));
                    continue;
                }
                replaced_blockless_compact = true;
            }

            let next_height = if compact.header.prev_block == [0u8; 32]
                && hash == params.hash_genesis_block
            {
                0
            } else {
                let prev_entry =
                    header_entry_with_pending(self, Some(&pending), &compact.header.prev_block)?
                        .ok_or(ChainStateError::MissingHeader)?;
                if prev_entry.is_failed() {
                    return Err(ChainStateError::InvalidHeader(
                        "parent header marked invalid",
                    ));
                }
                prev_entry.height + 1
            };

            if next_height > latest_cp || (next_height == latest_cp && compact.header.is_pon()) {
                if !compact.header.is_pon() {
                    return Err(ChainStateError::InvalidHeader(
                        "cmpheaders sent for non-checkpointed block",
                    ));
                }
                let guard = match reorg_guard {
                    Some(g) => g,
                    None => {
                        let g = self.reorg_guard_snapshot(params)?;
                        reorg_guard = Some(g);
                        g
                    }
                };
                if difficulty_window.is_none() {
                    difficulty_window = DifficultyWindow::bootstrap(
                        self,
                        compact.header.prev_block,
                        params,
                        Some(&pending),
                    );
                }
                if mtp_window.is_none() {
                    mtp_window =
                        MtpWindow::bootstrap(self, compact.header.prev_block, Some(&pending));
                }
                let (full_hash, mut entry) = self.validate_header_with_pending(
                    &compact.header,
                    params,
                    &mut pending,
                    true,
                    guard,
                    &mut difficulty_window,
                    &mut mtp_window,
                )?;
                entry.skip_hash =
                    self.resolve_skip_hash(entry.prev_hash, entry.height, Some(&pending))?;
                pending.insert(full_hash, entry.clone());
                if params
                    .checkpoints
                    .iter()
                    .any(|cp| cp.height == entry.height && cp.hash == full_hash)
                {
                    last_checkpoint_idx = Some(idx);
                }
                if active_tip.is_none_or(|(_, tip_h)| entry.height > tip_h) {
                    active_tip = Some((full_hash, entry.height));
                }
                let raw_header = self
                    .options
                    .store_block_headers
                    .then(|| compact.header.consensus_encode());
                staged_writes.push((full_hash, entry.clone(), raw_header));
                results.push((full_hash, entry));
                continue;
            }

            let entry = self.build_compact_header_entry(
                compact,
                params,
                latest_cp,
                Some(&pending),
                active_tip,
                &mut difficulty_window,
                &mut mtp_window,
            )?;
            if !compact.header.is_pon() && entry.height > 0 {
                last_new_pow_idx = Some(idx);
            }
            if params
                .checkpoints
                .iter()
                .any(|cp| cp.height == entry.height && cp.hash == hash)
            {
                last_checkpoint_idx = Some(idx);
            }
            let raw_header = (self.options.store_block_headers && compact.header.is_pon())
                .then(|| compact.header.consensus_encode());
            pending.insert(hash, entry.clone());
            if active_tip.is_none_or(|(_, tip_h)| entry.height > tip_h) {
                active_tip = Some((hash, entry.height));
            }
            staged_writes.push((hash, entry.clone(), raw_header));
            results.push((hash, entry));
        }

        if let Some(pow_idx) = last_new_pow_idx {
            if !last_checkpoint_idx.is_some_and(|cp_idx| cp_idx >= pow_idx) {
                return Err(ChainStateError::InvalidHeader(
                    "compact headers not anchored by checkpoint",
                ));
            }
        }

        for (hash, entry, raw_header) in staged_writes {
            self.index.put_header(batch, &hash, &entry);
            if let Some(encoded) = raw_header {
                batch.put(Column::BlockHeader, hash.to_vec(), encoded);
            }
            let work = entry.chainwork_value();
            let should_update_best = match best {
                Some((_, best_work)) => {
                    work > best_work || (replaced_blockless_compact && work >= best_work)
                }
                None => true,
            };
            if should_update_best {
                best = Some((hash, work));
                self.index.set_best_header(batch, &hash);
            }
        }

        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_compact_header_entry(
        &self,
        compact: &CompactBlockHeader,
        params: &ConsensusParams,
        latest_checkpoint: i32,
        pending: Option<&HashMap<Hash256, HeaderEntry>>,
        active_tip: Option<(Hash256, i32)>,
        difficulty_window: &mut Option<DifficultyWindow>,
        mtp_window: &mut Option<MtpWindow>,
    ) -> Result<HeaderEntry, ChainStateError> {
        let header = &compact.header;
        let hash = compact.block_hash();
        let prev_hash = header.prev_block;
        let is_genesis = prev_hash == [0u8; 32] && hash == params.hash_genesis_block;
        let prev_entry = if is_genesis {
            None
        } else {
            let entry = header_entry_with_pending(self, pending, &prev_hash)?
                .ok_or(ChainStateError::MissingHeader)?;
            if entry.is_failed() {
                return Err(ChainStateError::InvalidHeader(
                    "parent header marked invalid",
                ));
            }
            Some(entry)
        };
        let (height, prev_chainwork) = match prev_entry.as_ref() {
            Some(entry) => (entry.height + 1, entry.chainwork_value()),
            None => (0, primitive_types::U256::zero()),
        };

        if height > latest_checkpoint {
            return Err(ChainStateError::InvalidHeader(
                "cmpheaders sent for non-checkpointed block",
            ));
        }
        if !is_genesis && !header.is_pon() {
            if let Some((tip_hash, _)) = active_tip {
                if prev_hash != tip_hash {
                    return Err(ChainStateError::InvalidHeader(
                        "compact header forks from active header chain",
                    ));
                }
            }
        }
        if let Some(cp) = params.checkpoints.iter().find(|cp| cp.height == height) {
            if hash != cp.hash {
                return Err(ChainStateError::InvalidHeader("checkpoint mismatch"));
            }
        }
        for upgrade in &params.upgrades {
            if height == upgrade.activation_height {
                if let Some(expected_hash) = upgrade.hash_activation_block {
                    if hash != expected_hash {
                        return Err(ChainStateError::InvalidHeader(
                            "activation block hash mismatch",
                        ));
                    }
                }
            }
        }

        let pon_active = network_upgrade_active(height, &params.upgrades, UpgradeIndex::Pon);
        if header.version < MIN_BLOCK_VERSION {
            return Err(ChainStateError::InvalidHeader("block version too low"));
        }
        if pon_active && header.version < MIN_PON_BLOCK_VERSION {
            return Err(ChainStateError::InvalidHeader("pon block version too low"));
        }
        if pon_active != header.is_pon() {
            return Err(ChainStateError::InvalidHeader(
                "compact header version disagrees with pon activation",
            ));
        }

        if let Some(prev_entry) = prev_entry.as_ref() {
            let now = current_time_secs();
            let lwma_active = network_upgrade_active(height, &params.upgrades, UpgradeIndex::Lwma);
            let max_future = if !lwma_active {
                2 * 60 * 60
            } else if header.is_pon() {
                300
            } else {
                360
            };
            if header.time as i64 > now + max_future {
                return Err(ChainStateError::InvalidHeader(
                    "block timestamp too far in the future",
                ));
            }
            if header.is_pon() {
                if header.time as i64 <= prev_entry.time as i64 {
                    return Err(ChainStateError::InvalidHeader(
                        "pon block timestamp too early",
                    ));
                }
            } else {
                let mtp_opt = match mtp_window.as_mut() {
                    Some(window) if window.tip_hash == prev_hash => Some(window.median_time_past()),
                    _ => {
                        *mtp_window = MtpWindow::bootstrap(self, prev_hash, pending);
                        match mtp_window.as_ref() {
                            Some(window) if window.tip_hash == prev_hash => {
                                Some(window.median_time_past())
                            }
                            _ => {
                                match collect_headers(self, &prev_hash, MTP_WINDOW_SIZE, pending) {
                                    Ok(mtp_headers) => Some(median_time_past(&mtp_headers)),
                                    Err(ChainStateError::MissingHeader) => None,
                                    Err(err) => return Err(err),
                                }
                            }
                        }
                    }
                };
                if let Some(mtp) = mtp_opt {
                    if header.time as i64 <= mtp {
                        return Err(ChainStateError::InvalidHeader("block timestamp too early"));
                    }
                }
            }
        }

        if header.is_pon() {
            if !is_genesis {
                match self.expected_bits(&prev_hash, height, header.time as i64, params, pending) {
                    Ok(expected_bits) => {
                        if header.bits != expected_bits {
                            return Err(ChainStateError::InvalidHeader(
                                "unexpected difficulty bits",
                            ));
                        }
                    }
                    Err(ChainStateError::MissingHeader) => {}
                    Err(err) => return Err(err),
                }
            }
            pon_validation::validate_pon_header(header, height, params)?;
        } else {
            let target = compact_to_u256(header.bits)
                .map_err(|_| ChainStateError::InvalidHeader("invalid difficulty target"))?;
            if target.is_zero() {
                return Err(ChainStateError::InvalidHeader("pow target is zero"));
            }
            let pow_limit = primitive_types::U256::from_little_endian(&params.pow_limit);
            if target > pow_limit {
                return Err(ChainStateError::InvalidHeader("pow target above limit"));
            }
            if !is_genesis {
                let expected_res = match difficulty_window.as_mut() {
                    Some(window) if window.tip_hash == prev_hash => {
                        window.expected_bits(header.time as i64, params)
                    }
                    _ => {
                        *difficulty_window =
                            DifficultyWindow::bootstrap(self, prev_hash, params, pending);
                        match difficulty_window.as_mut() {
                            Some(window) if window.tip_hash == prev_hash => {
                                window.expected_bits(header.time as i64, params)
                            }
                            _ => self.expected_bits(
                                &prev_hash,
                                height,
                                header.time as i64,
                                params,
                                pending,
                            ),
                        }
                    }
                };
                match expected_res {
                    Ok(expected_bits) => {
                        if header.bits != expected_bits {
                            return Err(ChainStateError::InvalidHeader(
                                "unexpected difficulty bits",
                            ));
                        }
                    }
                    Err(ChainStateError::MissingHeader) => {}
                    Err(err) => return Err(err),
                }
            }
        }

        let work = if header.is_pon() {
            primitive_types::U256::from(1u64 << 40)
        } else {
            block_proof(header.bits)
                .map_err(|_| ChainStateError::InvalidHeader("invalid difficulty target"))?
        };
        let chainwork = checked_add_chainwork(prev_chainwork, work)?.to_big_endian();
        let skip_hash = self.resolve_skip_hash(prev_hash, height, pending)?;
        if !pon_active {
            if let Some(window) = difficulty_window.as_mut() {
                if window.tip_hash == prev_hash {
                    window.advance(hash, height, header.time, header.bits);
                } else {
                    *difficulty_window = None;
                }
            }
            if let Some(window) = mtp_window.as_mut() {
                if window.tip_hash == prev_hash {
                    window.advance(hash, height, header.time, header.bits);
                } else {
                    *mtp_window = None;
                }
            }
        } else {
            *difficulty_window = None;
            *mtp_window = None;
        }
        let status = if header.is_pon() {
            status_with_header(0)
        } else {
            status_with_compact_header(status_with_header(0))
        };
        Ok(HeaderEntry {
            prev_hash,
            skip_hash,
            height,
            chainwork,
            time: header.time,
            bits: header.bits,
            status,
        })
    }

    pub fn insert_headers_batch_with_pow(
        &self,
        headers: &[fluxd_primitives::block::BlockHeader],
        params: &ConsensusParams,
        batch: &mut WriteBatch,
        check_pow: bool,
    ) -> Result<Vec<(Hash256, HeaderEntry)>, ChainStateError> {
        let mut pending = HashMap::with_capacity(headers.len());
        let mut best = self.index.best_header()?.map(|tip| {
            (
                tip.hash,
                primitive_types::U256::from_big_endian(&tip.chainwork),
            )
        });
        let reorg_guard = self.reorg_guard_snapshot(params)?;
        let mut difficulty_window = headers
            .first()
            .and_then(|header| DifficultyWindow::bootstrap(self, header.prev_block, params, None));
        let mut mtp_window = headers
            .first()
            .and_then(|header| MtpWindow::bootstrap(self, header.prev_block, None));
        let mut results = Vec::with_capacity(headers.len());
        for header in headers {
            let (hash, entry) = self.insert_header_with_pending_and_hash(
                header,
                params,
                batch,
                &mut pending,
                &mut best,
                check_pow,
                reorg_guard,
                &mut difficulty_window,
                &mut mtp_window,
            )?;
            results.push((hash, entry));
        }
        Ok(results)
    }

    pub fn validate_headers_batch_with_cache(
        &self,
        headers: &[fluxd_primitives::block::BlockHeader],
        params: &ConsensusParams,
        pending: &mut HashMap<Hash256, HeaderEntry>,
        check_pow: bool,
        cache: &mut HeaderValidationCache,
    ) -> Result<Vec<(Hash256, HeaderEntry)>, ChainStateError> {
        if headers.is_empty() {
            return Ok(Vec::new());
        }
        let reorg_guard = self.reorg_guard_snapshot(params)?;
        if cache.difficulty_window.is_none() {
            cache.difficulty_window = headers.first().and_then(|header| {
                DifficultyWindow::bootstrap(self, header.prev_block, params, Some(pending))
            });
        }
        if cache.mtp_window.is_none() {
            cache.mtp_window = headers
                .first()
                .and_then(|header| MtpWindow::bootstrap(self, header.prev_block, Some(pending)));
        }
        let mut results = Vec::with_capacity(headers.len());
        for header in headers {
            let (hash, entry) = self.validate_header_with_pending(
                header,
                params,
                pending,
                check_pow,
                reorg_guard,
                &mut cache.difficulty_window,
                &mut cache.mtp_window,
            )?;
            results.push((hash, entry));
        }
        Ok(results)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_header_with_pending(
        &self,
        header: &fluxd_primitives::block::BlockHeader,
        params: &ConsensusParams,
        batch: &mut WriteBatch,
        pending: &mut HashMap<Hash256, HeaderEntry>,
        best: &mut Option<(Hash256, primitive_types::U256)>,
        check_pow: bool,
        reorg_guard: Option<(i32, Option<i32>)>,
        difficulty_window: &mut Option<DifficultyWindow>,
        mtp_window: &mut Option<MtpWindow>,
    ) -> Result<HeaderEntry, ChainStateError> {
        self.insert_header_with_pending_and_hash(
            header,
            params,
            batch,
            pending,
            best,
            check_pow,
            reorg_guard,
            difficulty_window,
            mtp_window,
        )
        .map(|(_, entry)| entry)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_header_with_pending_and_hash(
        &self,
        header: &fluxd_primitives::block::BlockHeader,
        params: &ConsensusParams,
        batch: &mut WriteBatch,
        pending: &mut HashMap<Hash256, HeaderEntry>,
        best: &mut Option<(Hash256, primitive_types::U256)>,
        check_pow: bool,
        reorg_guard: Option<(i32, Option<i32>)>,
        difficulty_window: &mut Option<DifficultyWindow>,
        mtp_window: &mut Option<MtpWindow>,
    ) -> Result<(Hash256, HeaderEntry), ChainStateError> {
        let hash = header.hash();
        if let Some(existing) = pending.get(&hash) {
            if !existing.is_compact_header() || existing.has_block() {
                return Ok((hash, existing.clone()));
            }
        }
        if let Some(existing) = self.header_entry(&hash)? {
            if existing.is_failed() {
                return Err(ChainStateError::InvalidHeader(
                    "header previously marked invalid",
                ));
            }
            if !existing.is_compact_header() || existing.has_block() {
                if self.options.store_block_headers
                    && self.store.get(Column::BlockHeader, &hash)?.is_none()
                {
                    batch.put(
                        Column::BlockHeader,
                        hash.to_vec(),
                        header.consensus_encode(),
                    );
                }
                if header.is_pon() {
                    let prev_hash = header.prev_block;
                    let is_genesis = prev_hash == [0u8; 32] && hash == params.hash_genesis_block;
                    if !is_genesis {
                        if let Some(prev_entry) =
                            header_entry_with_pending(self, Some(pending), &prev_hash)?
                        {
                            let prev_chainwork = prev_entry.chainwork_value();
                            let work = primitive_types::U256::from(1u64 << 40);
                            let expected_work = checked_add_chainwork(prev_chainwork, work)?;
                            if existing.chainwork_value() != expected_work {
                                let mut updated = existing.clone();
                                updated.chainwork = expected_work.to_big_endian();
                                self.index.put_header(batch, &hash, &updated);
                                pending.insert(hash, updated.clone());
                                let should_update_best = match best {
                                    Some((_, best_work)) => expected_work > *best_work,
                                    None => true,
                                };
                                if should_update_best {
                                    *best = Some((hash, expected_work));
                                    self.index.set_best_header(batch, &hash);
                                }
                                return Ok((hash, updated));
                            }
                        }
                    }
                }
                let existing_work = existing.chainwork_value();
                let should_update_best = match best {
                    Some((_, best_work)) => existing_work > *best_work,
                    None => true,
                };
                if should_update_best {
                    *best = Some((hash, existing_work));
                    self.index.set_best_header(batch, &hash);
                }
                pending.insert(hash, existing.clone());
                return Ok((hash, existing));
            }
        }

        let prev_hash = header.prev_block;
        let is_genesis = prev_hash == [0u8; 32] && hash == params.hash_genesis_block;
        let prev_entry = if is_genesis {
            None
        } else {
            let prev = header_entry_with_pending(self, Some(pending), &prev_hash)?
                .ok_or(ChainStateError::MissingHeader)?;
            if prev.is_failed() {
                return Err(ChainStateError::InvalidHeader(
                    "parent header marked invalid",
                ));
            }
            Some(prev)
        };
        let (height, prev_chainwork) = match prev_entry.as_ref() {
            Some(entry) => (entry.height + 1, entry.chainwork_value()),
            None => (0, primitive_types::U256::zero()),
        };

        if let Some(checkpoint) = params
            .checkpoints
            .iter()
            .find(|checkpoint| checkpoint.height == height)
        {
            if checkpoint.hash != hash {
                return Err(ChainStateError::InvalidHeader("checkpoint mismatch"));
            }
        }

        if let Some((best_block_height, last_checkpoint_height)) = reorg_guard {
            let reorg_depth = best_block_height as i64 - (height as i64 - 1);
            if reorg_depth >= max_reorg_depth(best_block_height as i64) {
                return Err(ChainStateError::InvalidHeader(
                    "forked chain older than max reorganization depth",
                ));
            }

            if let Some(cp_height) = last_checkpoint_height {
                if height < cp_height {
                    return Err(ChainStateError::InvalidHeader(
                        "forked chain older than last checkpoint",
                    ));
                }
            }
        }

        let pon_active = network_upgrade_active(height, &params.upgrades, UpgradeIndex::Pon);
        if header.version < MIN_BLOCK_VERSION {
            return Err(ChainStateError::InvalidHeader("block version too low"));
        }
        if pon_active && header.version < MIN_PON_BLOCK_VERSION {
            return Err(ChainStateError::InvalidHeader("pon block version too low"));
        }
        for upgrade in &params.upgrades {
            if height == upgrade.activation_height {
                if let Some(expected_hash) = upgrade.hash_activation_block {
                    if hash != expected_hash {
                        return Err(ChainStateError::InvalidHeader(
                            "activation block hash mismatch",
                        ));
                    }
                }
            }
        }
        if pon_active && !header.is_pon() {
            return Err(ChainStateError::InvalidHeader(
                "pon upgrade active but header is not pon",
            ));
        }
        if !pon_active && header.is_pon() {
            return Err(ChainStateError::InvalidHeader(
                "pon upgrade inactive but header is pon",
            ));
        }
        if let Some(prev_entry) = prev_entry.as_ref() {
            let now = current_time_secs();
            let lwma_active = network_upgrade_active(height, &params.upgrades, UpgradeIndex::Lwma);
            let max_future = if !lwma_active {
                2 * 60 * 60
            } else if header.is_pon() {
                300
            } else {
                360
            };
            if header.time as i64 > now + max_future {
                return Err(ChainStateError::InvalidHeader(
                    "block timestamp too far in the future",
                ));
            }
            if header.is_pon() {
                if header.time as i64 <= prev_entry.time as i64 {
                    return Err(ChainStateError::InvalidHeader(
                        "pon block timestamp too early",
                    ));
                }
            } else {
                let mtp = match mtp_window.as_mut() {
                    Some(window) if window.tip_hash == prev_hash => window.median_time_past(),
                    _ => {
                        *mtp_window = None;
                        let mtp_headers =
                            collect_headers(self, &prev_hash, MTP_WINDOW_SIZE, Some(pending))?;
                        median_time_past(&mtp_headers)
                    }
                };
                if header.time as i64 <= mtp {
                    return Err(ChainStateError::InvalidHeader("block timestamp too early"));
                }
            }
        }

        if !is_genesis {
            let expected_bits = if !pon_active {
                match difficulty_window.as_mut() {
                    Some(window) if window.tip_hash == prev_hash => {
                        window.expected_bits(header.time as i64, params)?
                    }
                    _ => self.expected_bits(
                        &prev_hash,
                        height,
                        header.time as i64,
                        params,
                        Some(pending),
                    )?,
                }
            } else {
                self.expected_bits(
                    &prev_hash,
                    height,
                    header.time as i64,
                    params,
                    Some(pending),
                )?
            };
            if header.bits != expected_bits {
                fluxd_log::log_warn!(
                    "unexpected difficulty bits at height {}: expected {:#x}, got {:#x}",
                    height,
                    expected_bits,
                    header.bits
                );
                return Err(ChainStateError::InvalidHeader("unexpected difficulty bits"));
            }
        }

        if header.is_pon() {
            pon_validation::validate_pon_header(header, height, params)?;
        } else if check_pow {
            pow_validation::validate_pow_header(header, height, params)?;
        }

        let chainwork = if header.is_pon() {
            let work = primitive_types::U256::from(1u64 << 40);
            let work = checked_add_chainwork(prev_chainwork, work)?;
            work.to_big_endian()
        } else {
            let work = block_proof(header.bits)
                .map_err(|_| ChainStateError::InvalidHeader("invalid difficulty target"))?;
            let work = checked_add_chainwork(prev_chainwork, work)?;
            work.to_big_endian()
        };

        let skip_hash = self.resolve_skip_hash(prev_hash, height, Some(pending))?;
        let entry = HeaderEntry {
            prev_hash,
            skip_hash,
            height,
            time: header.time,
            bits: header.bits,
            chainwork,
            status: status_with_header(0),
        };

        self.index.put_header(batch, &hash, &entry);
        if self.options.store_block_headers {
            batch.put(
                Column::BlockHeader,
                hash.to_vec(),
                header.consensus_encode(),
            );
        }
        pending.insert(hash, entry.clone());

        let new_work = primitive_types::U256::from_big_endian(&entry.chainwork);
        let should_update_best = match best {
            Some((best_hash, best_work)) => new_work > *best_work || *best_hash == hash,
            None => true,
        };
        if should_update_best {
            *best = Some((hash, new_work));
            self.index.set_best_header(batch, &hash);
        }

        if !pon_active {
            if let Some(window) = difficulty_window.as_mut() {
                if window.tip_hash == prev_hash {
                    window.advance(hash, height, header.time, header.bits);
                } else {
                    *difficulty_window = None;
                }
            }
            if let Some(window) = mtp_window.as_mut() {
                if window.tip_hash == prev_hash {
                    window.advance(hash, height, header.time, header.bits);
                } else {
                    *mtp_window = None;
                }
            }
        } else {
            *difficulty_window = None;
            *mtp_window = None;
        }

        Ok((hash, entry))
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_header_with_pending(
        &self,
        header: &fluxd_primitives::block::BlockHeader,
        params: &ConsensusParams,
        pending: &mut HashMap<Hash256, HeaderEntry>,
        check_pow: bool,
        reorg_guard: Option<(i32, Option<i32>)>,
        difficulty_window: &mut Option<DifficultyWindow>,
        mtp_window: &mut Option<MtpWindow>,
    ) -> Result<(Hash256, HeaderEntry), ChainStateError> {
        let hash = header.hash();
        if let Some(existing) = pending.get(&hash) {
            if !existing.is_compact_header() || existing.has_block() {
                return Ok((hash, existing.clone()));
            }
        }
        if let Some(existing) = self.header_entry(&hash)? {
            if existing.is_failed() {
                return Err(ChainStateError::InvalidHeader(
                    "header previously marked invalid",
                ));
            }
            if !existing.is_compact_header() || existing.has_block() {
                if header.is_pon() {
                    let prev_hash = header.prev_block;
                    let is_genesis = prev_hash == [0u8; 32] && hash == params.hash_genesis_block;
                    if !is_genesis {
                        if let Some(prev_entry) =
                            header_entry_with_pending(self, Some(pending), &prev_hash)?
                        {
                            let prev_chainwork = prev_entry.chainwork_value();
                            let work = primitive_types::U256::from(1u64 << 40);
                            let expected_work = checked_add_chainwork(prev_chainwork, work)?;
                            if existing.chainwork_value() != expected_work {
                                let mut updated = existing.clone();
                                updated.chainwork = expected_work.to_big_endian();
                                return Ok((hash, updated));
                            }
                        }
                    }
                }
                return Ok((hash, existing));
            }
        }

        let prev_hash = header.prev_block;
        let is_genesis = prev_hash == [0u8; 32] && hash == params.hash_genesis_block;
        let prev_entry = if is_genesis {
            None
        } else {
            let prev = header_entry_with_pending(self, Some(pending), &prev_hash)?
                .ok_or(ChainStateError::MissingHeader)?;
            if prev.is_failed() {
                return Err(ChainStateError::InvalidHeader(
                    "parent header marked invalid",
                ));
            }
            Some(prev)
        };
        let (height, prev_chainwork) = match prev_entry.as_ref() {
            Some(entry) => (entry.height + 1, entry.chainwork_value()),
            None => (0, primitive_types::U256::zero()),
        };

        if let Some(checkpoint) = params
            .checkpoints
            .iter()
            .find(|checkpoint| checkpoint.height == height)
        {
            if checkpoint.hash != hash {
                return Err(ChainStateError::InvalidHeader("checkpoint mismatch"));
            }
        }

        if let Some((best_block_height, last_checkpoint_height)) = reorg_guard {
            let reorg_depth = best_block_height as i64 - (height as i64 - 1);
            if reorg_depth >= max_reorg_depth(best_block_height as i64) {
                return Err(ChainStateError::InvalidHeader("reorg too deep"));
            }
            if let Some(cp_height) = last_checkpoint_height {
                if height < cp_height {
                    return Err(ChainStateError::InvalidHeader(
                        "forked chain older than last checkpoint",
                    ));
                }
            }
        }

        let pon_active = network_upgrade_active(height, &params.upgrades, UpgradeIndex::Pon);
        if header.is_pon() && !pon_active {
            return Err(ChainStateError::InvalidHeader(
                "pon upgrade inactive but header is pon",
            ));
        }
        if let Some(prev_entry) = prev_entry.as_ref() {
            let now = current_time_secs();
            let lwma_active = network_upgrade_active(height, &params.upgrades, UpgradeIndex::Lwma);
            let max_future = if !lwma_active {
                2 * 60 * 60
            } else if header.is_pon() {
                300
            } else {
                360
            };
            if header.time as i64 > now + max_future {
                return Err(ChainStateError::InvalidHeader(
                    "block timestamp too far in the future",
                ));
            }
            if header.is_pon() {
                if header.time as i64 <= prev_entry.time as i64 {
                    return Err(ChainStateError::InvalidHeader(
                        "pon block timestamp too early",
                    ));
                }
            } else {
                let mtp = match mtp_window.as_mut() {
                    Some(window) if window.tip_hash == prev_hash => window.median_time_past(),
                    _ => {
                        *mtp_window = None;
                        let mtp_headers =
                            collect_headers(self, &prev_hash, MTP_WINDOW_SIZE, Some(pending))?;
                        median_time_past(&mtp_headers)
                    }
                };
                if header.time as i64 <= mtp {
                    return Err(ChainStateError::InvalidHeader("block timestamp too early"));
                }
            }
        }

        if !is_genesis {
            let expected_bits = if !pon_active {
                match difficulty_window.as_mut() {
                    Some(window) if window.tip_hash == prev_hash => {
                        window.expected_bits(header.time as i64, params)?
                    }
                    _ => self.expected_bits(
                        &prev_hash,
                        height,
                        header.time as i64,
                        params,
                        Some(pending),
                    )?,
                }
            } else {
                self.expected_bits(
                    &prev_hash,
                    height,
                    header.time as i64,
                    params,
                    Some(pending),
                )?
            };
            if header.bits != expected_bits {
                fluxd_log::log_warn!(
                    "unexpected difficulty bits at height {}: expected {:#x}, got {:#x}",
                    height,
                    expected_bits,
                    header.bits
                );
                return Err(ChainStateError::InvalidHeader("unexpected difficulty bits"));
            }
        }

        if header.is_pon() {
            pon_validation::validate_pon_header(header, height, params)?;
        } else if check_pow {
            pow_validation::validate_pow_header(header, height, params)?;
        }

        let chainwork = if header.is_pon() {
            let work = primitive_types::U256::from(1u64 << 40);
            let work = checked_add_chainwork(prev_chainwork, work)?;
            work.to_big_endian()
        } else {
            let work = block_proof(header.bits)
                .map_err(|_| ChainStateError::InvalidHeader("invalid difficulty target"))?;
            let work = checked_add_chainwork(prev_chainwork, work)?;
            work.to_big_endian()
        };

        let entry = HeaderEntry {
            prev_hash,
            skip_hash: [0u8; 32],
            height,
            time: header.time,
            bits: header.bits,
            chainwork,
            status: status_with_header(0),
        };

        pending.insert(hash, entry.clone());
        if !pon_active {
            if let Some(window) = difficulty_window.as_mut() {
                if window.tip_hash == prev_hash {
                    window.advance(hash, height, header.time, header.bits);
                } else {
                    *difficulty_window = None;
                }
            }
            if let Some(window) = mtp_window.as_mut() {
                if window.tip_hash == prev_hash {
                    window.advance(hash, height, header.time, header.bits);
                } else {
                    *mtp_window = None;
                }
            }
        } else {
            *difficulty_window = None;
            *mtp_window = None;
        }

        Ok((hash, entry))
    }

    fn expected_bits(
        &self,
        prev_hash: &fluxd_consensus::Hash256,
        height: i32,
        next_time: i64,
        params: &ConsensusParams,
        pending: Option<&HashMap<Hash256, HeaderEntry>>,
    ) -> Result<u32, ChainStateError> {
        if height == 0 {
            return Ok(block_bits_from_params(params));
        }

        if network_upgrade_active(height, &params.upgrades, UpgradeIndex::Pon) {
            return expected_pon_bits(self, prev_hash, height, params, pending);
        }

        // LWMA/LWMA3 require the previous block (height - N) for the first solvetime.
        let lwma_window = params.zawy_lwma_averaging_window.saturating_add(1);
        let window = params.digishield_averaging_window.max(lwma_window) as usize;
        let chain = collect_headers(self, prev_hash, window, pending)?;
        fluxd_pow::difficulty::get_next_work_required(&chain, Some(next_time), params)
            .map_err(|_| ChainStateError::InvalidHeader("difficulty calculation failed"))
    }

    pub fn next_work_required_bits(
        &self,
        prev_hash: &fluxd_consensus::Hash256,
        height: i32,
        next_time: i64,
        params: &ConsensusParams,
    ) -> Result<u32, ChainStateError> {
        self.expected_bits(prev_hash, height, next_time, params, None)
    }

    /// Trims in-memory IBD caches down to lean steady-state caps, lowers their
    /// effective capacity so steady-state sync stays bounded, and frees excess
    /// heap allocations once the node catches up to the network tip.
    /// Returns `(utxos_evicted, headers_evicted, fluxnode_keys_evicted)`.
    pub fn trim_caches_post_ibd(&self) -> (usize, usize, usize) {
        const POST_IBD_UTXO_CACHE_TARGET: usize = 32_768;
        const POST_IBD_HEADER_CACHE_TARGET: usize = 4_096;
        const POST_IBD_FLUXNODE_KEY_CACHE_TARGET: usize = 4_096;
        let utxos = self
            .utxo_cache
            .lock()
            .map(|mut cache| cache.trim_to(POST_IBD_UTXO_CACHE_TARGET))
            .unwrap_or(0);
        let headers = self
            .header_cache
            .lock()
            .map(|mut cache| cache.trim_to(POST_IBD_HEADER_CACHE_TARGET))
            .unwrap_or(0);
        let fn_keys = self
            .fluxnode_key_cache
            .lock()
            .map(|mut cache| cache.trim_to(POST_IBD_FLUXNODE_KEY_CACHE_TARGET))
            .unwrap_or(0);
        (utxos, headers, fn_keys)
    }

    /// Restores in-memory caches back to their configured IBD `max_capacity`
    /// when re-entering catch-up / initial block download (`gap > 100`).
    pub fn restore_ibd_cache_capacities(&self) {
        if let Ok(mut cache) = self.utxo_cache.lock() {
            cache.restore_capacity();
        }
        if let Ok(mut cache) = self.header_cache.lock() {
            cache.restore_capacity();
        }
        if let Ok(mut cache) = self.fluxnode_key_cache.lock() {
            cache.restore_capacity();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_fluxnode_tx<H1: std::hash::BuildHasher, H2: std::hash::BuildHasher>(
        &self,
        tx: &Transaction,
        txid: &Hash256,
        height: i32,
        params: &ChainParams,
        created_utxos: &HashMap<OutPointKey, CreatedUtxo, H1>,
        spent_outpoints: &HashSet<OutPointKey, H2>,
        operator_pubkeys: &HashMap<OutPoint, Vec<u8>>,
        signature_checks: Option<&mut Vec<FluxnodeSigCheck>>,
        start_meta: &mut HashMap<OutPoint, FluxnodeStartMeta>,
    ) -> Result<(), ChainStateError> {
        let mut ignored_preverified_checks = 0u64;
        self.validate_fluxnode_tx_inner(
            tx,
            txid,
            height,
            params,
            created_utxos,
            spent_outpoints,
            operator_pubkeys,
            signature_checks,
            None,
            &mut ignored_preverified_checks,
            start_meta,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_fluxnode_tx_inner<H1: std::hash::BuildHasher, H2: std::hash::BuildHasher>(
        &self,
        tx: &Transaction,
        txid: &Hash256,
        height: i32,
        params: &ChainParams,
        created_utxos: &HashMap<OutPointKey, CreatedUtxo, H1>,
        spent_outpoints: &HashSet<OutPointKey, H2>,
        operator_pubkeys: &HashMap<OutPoint, Vec<u8>>,
        signature_checks: Option<&mut Vec<FluxnodeSigCheck>>,
        preverified: Option<&PreverifiedFluxnodeEntry>,
        preverified_sig_checks: &mut u64,
        start_meta: &mut HashMap<OutPoint, FluxnodeStartMeta>,
    ) -> Result<(), ChainStateError> {
        let Some(fluxnode) = tx.fluxnode.as_ref() else {
            return Ok(());
        };

        match fluxnode {
            FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => {
                if start.collateral == OutPoint::null() {
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode start has null collateral",
                    )));
                }
                if operator_pubkeys.contains_key(&start.collateral)
                    || !self.fluxnode_start_allowed(&start.collateral)?
                {
                    if let Ok(Some(record)) = self.fluxnode_record(&start.collateral) {
                        fluxd_log::log_debug!(
                            "fluxnode start rejected at height {}: tx {} collateral {} (start_height {} last_confirmed {})",
                            height,
                            hash256_to_hex(txid),
                            outpoint_to_string(&start.collateral),
                            record.start_height,
                            record.last_confirmed_height
                        );
                    }
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode start collateral already registered",
                    )));
                }

                let collateral = self.lookup_fluxnode_collateral(
                    &start.collateral,
                    created_utxos,
                    spent_outpoints,
                )?;
                ensure_fluxnode_collateral_mature(collateral.height, height)?;
                validate_fluxnode_collateral_script(
                    &collateral.script_pubkey,
                    height,
                    &start.collateral_pubkey,
                    start.sig_time,
                    params,
                    None,
                )?;
                let tier =
                    fluxnode_tier_from_collateral(height, collateral.value, &params.fluxnode)
                        .ok_or({
                            ChainStateError::Validation(ValidationError::Fluxnode(
                                "fluxnode collateral amount invalid",
                            ))
                        })?;
                start_meta.insert(
                    start.collateral.clone(),
                    FluxnodeStartMeta {
                        tier,
                        collateral_value: collateral.value,
                    },
                );

                if let Some(PreverifiedFluxnodeEntry::Start(recovered)) = preverified {
                    *preverified_sig_checks = preverified_sig_checks.saturating_add(1);
                    let recovered = recovered.map_err(|msg| {
                        ChainStateError::Validation(ValidationError::Fluxnode(msg))
                    })?;
                    if start.collateral_pubkey.is_empty()
                        || recovered.as_slice() != start.collateral_pubkey.as_slice()
                    {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode start signature invalid",
                        )));
                    }
                } else {
                    let message = hash256_to_hex_bytes(txid);
                    if let Some(signature_checks) = signature_checks {
                        signature_checks.push(FluxnodeSigCheck {
                            pubkeys: FluxnodeSigPubkeys::Single(Arc::from(
                                start.collateral_pubkey.as_slice(),
                            )),
                            signature: start.sig.clone(),
                            message: message.to_vec(),
                            error: "fluxnode start signature invalid",
                        });
                    } else {
                        verify_signed_message(&start.collateral_pubkey, &start.sig, &message)
                            .map_err(|_| {
                                ChainStateError::Validation(ValidationError::Fluxnode(
                                    "fluxnode start signature invalid",
                                ))
                            })?;
                    }
                }
            }
            FluxnodeTx::V6(FluxnodeTxV6::Start(start)) => match &start.variant {
                FluxnodeStartVariantV6::Normal {
                    collateral,
                    collateral_pubkey,
                    sig_time,
                    sig,
                    ..
                } => {
                    if *collateral == OutPoint::null() {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode start has null collateral",
                        )));
                    }
                    if operator_pubkeys.contains_key(collateral)
                        || !self.fluxnode_start_allowed(collateral)?
                    {
                        if let Ok(Some(record)) = self.fluxnode_record(collateral) {
                            fluxd_log::log_debug!(
                                "fluxnode start rejected at height {}: tx {} collateral {} (start_height {} last_confirmed {})",
                                height,
                                hash256_to_hex(txid),
                                outpoint_to_string(collateral),
                                record.start_height,
                                record.last_confirmed_height
                            );
                        }
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode start collateral already registered",
                        )));
                    }

                    let collateral_entry = self.lookup_fluxnode_collateral(
                        collateral,
                        created_utxos,
                        spent_outpoints,
                    )?;
                    ensure_fluxnode_collateral_mature(collateral_entry.height, height)?;
                    validate_fluxnode_collateral_script(
                        &collateral_entry.script_pubkey,
                        height,
                        collateral_pubkey,
                        *sig_time,
                        params,
                        None,
                    )?;
                    let tier = fluxnode_tier_from_collateral(
                        height,
                        collateral_entry.value,
                        &params.fluxnode,
                    )
                    .ok_or({
                        ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode collateral amount invalid",
                        ))
                    })?;
                    start_meta.insert(
                        collateral.clone(),
                        FluxnodeStartMeta {
                            tier,
                            collateral_value: collateral_entry.value,
                        },
                    );

                    if script_p2pkh_hash(&collateral_entry.script_pubkey).is_none() {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode normal collateral not p2pkh",
                        )));
                    }

                    let signing_as_delegate = start.using_delegates
                        && start
                            .delegates
                            .as_ref()
                            .is_some_and(|delegates| delegates.kind == FluxnodeDelegates::SIGNING);

                    if let Some(PreverifiedFluxnodeEntry::Start(recovered)) = preverified {
                        *preverified_sig_checks = preverified_sig_checks.saturating_add(1);
                        let recovered = recovered.map_err(|msg| {
                            ChainStateError::Validation(ValidationError::Fluxnode(msg))
                        })?;
                        let matched = if signing_as_delegate {
                            let delegate_pubkeys =
                                self.delegate_pubkeys_for_outpoint(collateral)?;
                            delegate_pubkeys.iter().any(|pubkey| {
                                !pubkey.is_empty() && pubkey.as_ref() == recovered.as_slice()
                            })
                        } else {
                            !collateral_pubkey.is_empty()
                                && collateral_pubkey.as_slice() == recovered.as_slice()
                        };
                        if !matched {
                            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                                "fluxnode start signature invalid",
                            )));
                        }
                    } else {
                        let message = hash256_to_hex_bytes(txid);
                        if signing_as_delegate {
                            let delegate_pubkeys =
                                self.delegate_pubkeys_for_outpoint(collateral)?;
                            if let Some(signature_checks) = signature_checks {
                                signature_checks.push(FluxnodeSigCheck {
                                    pubkeys: FluxnodeSigPubkeys::Any(delegate_pubkeys),
                                    signature: sig.clone(),
                                    message: message.to_vec(),
                                    error: "fluxnode start signature invalid",
                                });
                            } else {
                                let recovered = recover_signed_message_pubkey_bytes(sig, &message)
                                    .map_err(|_| {
                                        ChainStateError::Validation(ValidationError::Fluxnode(
                                            "fluxnode start signature invalid",
                                        ))
                                    })?;
                                if !delegate_pubkeys.iter().any(|pubkey| {
                                    !pubkey.is_empty() && pubkey.as_ref() == recovered.as_slice()
                                }) {
                                    return Err(ChainStateError::Validation(
                                        ValidationError::Fluxnode(
                                            "fluxnode start signature invalid",
                                        ),
                                    ));
                                }
                            }
                        } else if let Some(signature_checks) = signature_checks {
                            signature_checks.push(FluxnodeSigCheck {
                                pubkeys: FluxnodeSigPubkeys::Single(Arc::from(
                                    collateral_pubkey.as_slice(),
                                )),
                                signature: sig.clone(),
                                message: message.to_vec(),
                                error: "fluxnode start signature invalid",
                            });
                        } else {
                            verify_signed_message(collateral_pubkey, sig, &message).map_err(
                                |_| {
                                    ChainStateError::Validation(ValidationError::Fluxnode(
                                        "fluxnode start signature invalid",
                                    ))
                                },
                            )?;
                        }
                    }
                }
                FluxnodeStartVariantV6::P2sh {
                    collateral,
                    redeem_script,
                    sig_time,
                    sig,
                    ..
                } => {
                    if *collateral == OutPoint::null() {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode start has null collateral",
                        )));
                    }
                    if redeem_script.len() > MAX_SCRIPT_SIZE {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode redeem script too large",
                        )));
                    }
                    if operator_pubkeys.contains_key(collateral)
                        || !self.fluxnode_start_allowed(collateral)?
                    {
                        if let Ok(Some(record)) = self.fluxnode_record(collateral) {
                            fluxd_log::log_debug!(
                                "fluxnode start rejected at height {}: tx {} collateral {} (start_height {} last_confirmed {})",
                                height,
                                hash256_to_hex(txid),
                                outpoint_to_string(collateral),
                                record.start_height,
                                record.last_confirmed_height
                            );
                        }
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode start collateral already registered",
                        )));
                    }

                    let raw_pubkeys = parse_multisig_redeem_script(redeem_script).ok_or({
                        ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode redeem script not multisig",
                        ))
                    })?;

                    let collateral_entry = self.lookup_fluxnode_collateral(
                        collateral,
                        created_utxos,
                        spent_outpoints,
                    )?;
                    ensure_fluxnode_collateral_mature(collateral_entry.height, height)?;
                    validate_fluxnode_collateral_script(
                        &collateral_entry.script_pubkey,
                        height,
                        &[],
                        *sig_time,
                        params,
                        Some(redeem_script),
                    )?;
                    let tier = fluxnode_tier_from_collateral(
                        height,
                        collateral_entry.value,
                        &params.fluxnode,
                    )
                    .ok_or({
                        ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode collateral amount invalid",
                        ))
                    })?;
                    start_meta.insert(
                        collateral.clone(),
                        FluxnodeStartMeta {
                            tier,
                            collateral_value: collateral_entry.value,
                        },
                    );

                    if script_p2sh_hash(&collateral_entry.script_pubkey).is_none() {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode p2sh collateral not p2sh",
                        )));
                    }

                    let signing_as_delegate = start.using_delegates
                        && start
                            .delegates
                            .as_ref()
                            .is_some_and(|delegates| delegates.kind == FluxnodeDelegates::SIGNING);

                    if let Some(PreverifiedFluxnodeEntry::Start(recovered)) = preverified {
                        *preverified_sig_checks = preverified_sig_checks.saturating_add(1);
                        let matched = if signing_as_delegate {
                            let delegate_pubkeys =
                                self.delegate_pubkeys_for_outpoint(collateral)?;
                            let recovered = recovered.map_err(|msg| {
                                ChainStateError::Validation(ValidationError::Fluxnode(msg))
                            })?;
                            delegate_pubkeys.iter().any(|pubkey| {
                                !pubkey.is_empty() && pubkey.as_ref() == recovered.as_slice()
                            })
                        } else {
                            let pubkeys = filter_valid_cpubkeys(raw_pubkeys).ok_or({
                                ChainStateError::Validation(ValidationError::Fluxnode(
                                    "fluxnode redeem script has no valid pubkeys",
                                ))
                            })?;
                            let recovered = recovered.map_err(|msg| {
                                ChainStateError::Validation(ValidationError::Fluxnode(msg))
                            })?;
                            pubkeys.iter().any(|pubkey| {
                                !pubkey.is_empty() && pubkey.as_slice() == recovered.as_slice()
                            })
                        };
                        if !matched {
                            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                                "fluxnode start signature invalid",
                            )));
                        }
                    } else {
                        let message = hash256_to_hex_bytes(txid);
                        if signing_as_delegate {
                            let delegate_pubkeys =
                                self.delegate_pubkeys_for_outpoint(collateral)?;
                            if let Some(signature_checks) = signature_checks {
                                signature_checks.push(FluxnodeSigCheck {
                                    pubkeys: FluxnodeSigPubkeys::Any(delegate_pubkeys),
                                    signature: sig.clone(),
                                    message: message.to_vec(),
                                    error: "fluxnode start signature invalid",
                                });
                            } else {
                                let recovered = recover_signed_message_pubkey_bytes(sig, &message)
                                    .map_err(|_| {
                                        ChainStateError::Validation(ValidationError::Fluxnode(
                                            "fluxnode start signature invalid",
                                        ))
                                    })?;
                                if !delegate_pubkeys.iter().any(|pubkey| {
                                    !pubkey.is_empty() && pubkey.as_ref() == recovered.as_slice()
                                }) {
                                    return Err(ChainStateError::Validation(
                                        ValidationError::Fluxnode(
                                            "fluxnode start signature invalid",
                                        ),
                                    ));
                                }
                            }
                        } else {
                            let pubkeys = filter_valid_cpubkeys(raw_pubkeys).ok_or({
                                ChainStateError::Validation(ValidationError::Fluxnode(
                                    "fluxnode redeem script has no valid pubkeys",
                                ))
                            })?;
                            if let Some(signature_checks) = signature_checks {
                                let pubkeys = pubkeys
                                    .into_iter()
                                    .map(|pubkey| Arc::from(pubkey.into_boxed_slice()))
                                    .collect();
                                signature_checks.push(FluxnodeSigCheck {
                                    pubkeys: FluxnodeSigPubkeys::Any(pubkeys),
                                    signature: sig.clone(),
                                    message: message.to_vec(),
                                    error: "fluxnode start signature invalid",
                                });
                            } else {
                                let recovered = recover_signed_message_pubkey_bytes(sig, &message)
                                    .map_err(|_| {
                                        ChainStateError::Validation(ValidationError::Fluxnode(
                                            "fluxnode start signature invalid",
                                        ))
                                    })?;
                                if !pubkeys.iter().any(|pubkey| {
                                    !pubkey.is_empty() && pubkey.as_slice() == recovered.as_slice()
                                }) {
                                    return Err(ChainStateError::Validation(
                                        ValidationError::Fluxnode(
                                            "fluxnode start signature invalid",
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                }
            },
            FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm))
            | FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm)) => {
                if confirm.collateral == OutPoint::null() {
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode confirm has null collateral",
                    )));
                }
                if confirm.sig.is_empty() || confirm.benchmark_sig.is_empty() {
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode confirm missing signatures",
                    )));
                }
                if !(1..=3).contains(&confirm.benchmark_tier) {
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode confirm has invalid benchmarking tier",
                    )));
                }
                if confirm.update_type > 1 {
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode confirm has invalid update type",
                    )));
                }

                let max_ip_len = if confirm.benchmark_sig_time >= 1_647_262_800 {
                    60
                } else {
                    40
                };
                if confirm.ip_bytes().len() > max_ip_len {
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode confirm ip too large",
                    )));
                }

                // Matches C++ CCoinsViewCache::CheckFluxnodeTxInput (`coins.cpp:630-686`,
                // called in `main.cpp:3959` for BOTH START and CONFIRM transactions).
                let collateral_entry = self.lookup_fluxnode_collateral(
                    &confirm.collateral,
                    created_utxos,
                    spent_outpoints,
                )?;
                ensure_fluxnode_collateral_mature(collateral_entry.height, height)?;
                fluxnode_tier_from_collateral(height, collateral_entry.value, &params.fluxnode)
                    .ok_or({
                        ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode collateral amount invalid",
                        ))
                    })?;

                let record = self.fluxnode_record(&confirm.collateral)?.ok_or({
                    ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode confirm missing start record",
                    ))
                })?;
                if record.tier > confirm.benchmark_tier {
                    return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                        "fluxnode confirm benchmark tier too low for collateral",
                    )));
                }
                match confirm.update_type {
                    0 => {
                        if record.status != FluxnodeStatus::Started {
                            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                                "fluxnode initial confirm requires started status",
                            )));
                        }
                    }
                    1 => {
                        if record.status != FluxnodeStatus::Confirmed {
                            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                                "fluxnode update confirm requires confirmed status",
                            )));
                        }
                        let distance = i64::from(height) - i64::from(record.last_confirmed_height);
                        let ip_change_ok = network_upgrade_active(
                            height,
                            &params.consensus.upgrades,
                            UpgradeIndex::Flux,
                        ) && confirm.ip_bytes() != record.ip_bytes()
                            && distance
                                >= i64::from(FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_IP_CHANGE_V1);
                        if !ip_change_ok {
                            let min_distance = if network_upgrade_active(
                                height,
                                &params.consensus.upgrades,
                                UpgradeIndex::Pon,
                            ) {
                                FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V3
                            } else if network_upgrade_active(
                                height,
                                &params.consensus.upgrades,
                                UpgradeIndex::Halving,
                            ) {
                                FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V2
                            } else {
                                FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V1
                            };
                            if distance <= i64::from(min_distance) {
                                return Err(ChainStateError::Validation(
                                    ValidationError::Fluxnode("fluxnode update confirm too soon"),
                                ));
                            }
                        }
                    }
                    _ => {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode confirm has invalid update type",
                        )));
                    }
                }

                let operator_pubkey =
                    if let Some(pubkey) = operator_pubkeys.get(&confirm.collateral) {
                        Arc::from(pubkey.as_slice())
                    } else {
                        self.fluxnode_key_bytes(record.operator_pubkey)?.ok_or({
                            ChainStateError::Validation(ValidationError::Fluxnode(
                                "fluxnode operator pubkey missing",
                            ))
                        })?
                    };

                if let Some(PreverifiedFluxnodeEntry::Confirm {
                    operator,
                    benchmark_verified,
                }) = preverified
                {
                    *preverified_sig_checks = preverified_sig_checks.saturating_add(2);
                    let recovered = operator.map_err(|msg| {
                        ChainStateError::Validation(ValidationError::Fluxnode(msg))
                    })?;
                    if operator_pubkey.is_empty()
                        || recovered.as_slice() != operator_pubkey.as_ref()
                    {
                        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode confirm signature invalid",
                        )));
                    }
                    benchmark_verified.map_err(|msg| {
                        ChainStateError::Validation(ValidationError::Fluxnode(msg))
                    })?;
                } else {
                    let msg = fluxnode_confirm_message(confirm);

                    let benchmark_key = select_timed_pubkey(
                        params.fluxnode.benchmarking_public_keys,
                        confirm.benchmark_sig_time,
                    )
                    .ok_or({
                        ChainStateError::Validation(ValidationError::Fluxnode(
                            "fluxnode benchmark key missing",
                        ))
                    })?;
                    let benchmark_pubkey = hex_to_bytes_cached(benchmark_key.key).ok_or({
                        ChainStateError::Validation(ValidationError::Fluxnode(
                            "invalid benchmark pubkey",
                        ))
                    })?;

                    let benchmark_msg = fluxnode_benchmark_message(confirm);

                    if let Some(signature_checks) = signature_checks {
                        signature_checks.push(FluxnodeSigCheck {
                            pubkeys: FluxnodeSigPubkeys::Single(operator_pubkey),
                            signature: confirm.sig.clone(),
                            message: msg,
                            error: "fluxnode confirm signature invalid",
                        });
                        signature_checks.push(FluxnodeSigCheck {
                            pubkeys: FluxnodeSigPubkeys::Single(benchmark_pubkey),
                            signature: confirm.benchmark_sig.clone(),
                            message: benchmark_msg,
                            error: "fluxnode benchmark signature invalid",
                        });
                    } else {
                        verify_signed_message(operator_pubkey.as_ref(), &confirm.sig, &msg)
                            .map_err(|_| {
                                ChainStateError::Validation(ValidationError::Fluxnode(
                                    "fluxnode confirm signature invalid",
                                ))
                            })?;
                        verify_signed_message(
                            benchmark_pubkey.as_ref(),
                            &confirm.benchmark_sig,
                            &benchmark_msg,
                        )
                        .map_err(|_| {
                            ChainStateError::Validation(ValidationError::Fluxnode(
                                "fluxnode benchmark signature invalid",
                            ))
                        })?;
                    }
                }
            }
        }

        Ok(())
    }

    fn lookup_fluxnode_collateral<H1: std::hash::BuildHasher, H2: std::hash::BuildHasher>(
        &self,
        outpoint: &OutPoint,
        created_utxos: &HashMap<OutPointKey, CreatedUtxo, H1>,
        spent_outpoints: &HashSet<OutPointKey, H2>,
    ) -> Result<UtxoEntry, ChainStateError> {
        let key = outpoint_key_bytes(outpoint);
        if spent_outpoints.contains(&key) {
            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode collateral spent in block",
            )));
        }
        if let Some(entry) = created_utxos.get(&key) {
            return Ok(entry.entry.clone());
        }
        self.utxo_entry_cached(key)?.ok_or({
            ChainStateError::Validation(ValidationError::Fluxnode("fluxnode collateral not found"))
        })
    }

    pub fn fluxnode_record(
        &self,
        outpoint: &OutPoint,
    ) -> Result<Option<FluxnodeRecord>, ChainStateError> {
        let key = outpoint_key_bytes(outpoint);
        let Some(bytes) = self.store.get(Column::Fluxnode, key.as_bytes())? else {
            return Ok(None);
        };
        FluxnodeRecord::decode(&bytes)
            .map(Some)
            .map_err(|_| ChainStateError::CorruptIndex("invalid fluxnode record"))
    }

    fn fluxnode_start_allowed(&self, outpoint: &OutPoint) -> Result<bool, ChainStateError> {
        // Matches C++ CheckNewStartTx (`fluxnode.cpp:445-477`) + CheckIfConfirmed (`main.cpp:1507`):
        // a START tx is allowed iff the collateral is not currently in Started, DosProtection,
        // or Confirmed state. Expired DoS and Confirmed records are deleted from `Column::Fluxnode`
        // when their expiration block connects.
        Ok(self.fluxnode_record(outpoint)?.is_none())
    }

    fn ensure_fluxnode_payments_cache_loaded(&self) -> Result<(), ChainStateError> {
        let mut cache = self
            .fluxnode_payments
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("fluxnode payments cache lock poisoned"))?;
        if cache.initialized {
            return Ok(());
        }
        cache.reset();

        self.store
            .for_each_prefix(Column::Fluxnode, &[], &mut |_, value| {
                let record = FluxnodeRecord::decode(value)
                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                cache.upsert_record(&record);
                Ok(())
            })?;
        Ok(())
    }

    fn fluxnode_payee_script(
        &self,
        outpoint: &OutPoint,
        meta: FluxnodePaymentMeta,
        params: &ChainParams,
    ) -> Result<Option<Vec<u8>>, ChainStateError> {
        let p2sh_script = |hash: &[u8; 20]| {
            let mut script = Vec::with_capacity(23);
            script.extend_from_slice(&[0xa9, 0x14]);
            script.extend_from_slice(hash);
            script.push(0x87);
            script
        };
        let p2pkh_script = |hash: &[u8; 20]| {
            let mut script = Vec::with_capacity(25);
            script.extend_from_slice(&[0x76, 0xa9, 0x14]);
            script.extend_from_slice(hash);
            script.extend_from_slice(&[0x88, 0xac]);
            script
        };

        if let Some(redeem_key) = meta.p2sh_script {
            let redeem_script =
                self.fluxnode_key_bytes(redeem_key)?
                    .ok_or(ChainStateError::CorruptIndex(
                        "missing fluxnode redeem script",
                    ))?;
            let script_hash = hash160(&redeem_script);
            return Ok(Some(p2sh_script(&script_hash)));
        }

        let collateral_key = meta.collateral_pubkey.ok_or(ChainStateError::CorruptIndex(
            "missing fluxnode collateral pubkey key",
        ))?;
        let pubkey_bytes =
            self.fluxnode_key_bytes(collateral_key)?
                .ok_or(ChainStateError::CorruptIndex(
                    "missing fluxnode collateral pubkey bytes",
                ))?;

        let is_p2sh_signing_key = params.fluxnode.p2sh_public_keys.iter().any(|key| {
            hex_to_bytes_cached(key.key)
                .is_some_and(|expected| expected.as_ref() == pubkey_bytes.as_ref())
        });
        if is_p2sh_signing_key {
            let Some(utxo) = self.utxo_entry(outpoint)? else {
                return Ok(None);
            };
            return Ok(Some(utxo.script_pubkey));
        }

        Ok(Some(p2pkh_script(&hash160(pubkey_bytes.as_ref()))))
    }

    fn next_fluxnode_payee(
        &self,
        tier: u8,
        pay_height: i32,
        params: &ChainParams,
    ) -> Result<Option<(OutPoint, Vec<u8>)>, ChainStateError> {
        if !(1..=3).contains(&tier) || pay_height < 0 {
            return Ok(None);
        }
        self.ensure_fluxnode_payments_cache_loaded()?;

        let tier_index = (tier - 1) as usize;
        let mut skip = 0usize;

        // Read-only traversal matching C++ `FluxnodeCache::GetNextPayment`
        // (`src/fluxnode/fluxnode.cpp:713-775`): select the first entry in
        // deterministic order that is still confirmed, without skipping on
        // expiry, UTXO lookup, or collateral value-tier mismatch.
        // (`FluxnodePaymentsCache` is mutated ONLY in `commit_batch`.)
        loop {
            let (key, meta) = {
                let cache = self.fluxnode_payments.lock().map_err(|_| {
                    ChainStateError::CorruptIndex("fluxnode payments cache lock poisoned")
                })?;
                let Some(key) = cache.by_tier[tier_index].iter().nth(skip).copied() else {
                    return Ok(None);
                };
                let Some(meta) = cache.meta_by_outpoint.get(&key.outpoint).copied() else {
                    skip += 1;
                    continue;
                };
                let is_confirmed = cache
                    .records_by_outpoint
                    .get(&key.outpoint)
                    .is_some_and(|record| record.status == FluxnodeStatus::Confirmed);
                if !is_confirmed {
                    skip += 1;
                    continue;
                }
                (key, meta)
            };
            skip += 1;

            if meta.tier != tier {
                continue;
            }

            let outpoint = key.outpoint.to_outpoint();
            let Some(script_pubkey) = self.fluxnode_payee_script(&outpoint, meta, params)? else {
                return Ok(None);
            };
            return Ok(Some((outpoint, script_pubkey)));
        }
    }

    fn expected_fluxnode_payouts(
        &self,
        height: i32,
        params: &ChainParams,
    ) -> Result<Vec<FluxnodePayout>, ChainStateError> {
        if (height as i64) < params.fluxnode.start_payments_height {
            return Ok(Vec::new());
        }
        let pay_height = height.saturating_sub(1);
        let block_value = block_subsidy(height, &params.consensus);
        let mut payouts = Vec::new();
        for tier in 1u8..=3u8 {
            if let Some((outpoint, script_pubkey)) =
                self.next_fluxnode_payee(tier, pay_height, params)?
            {
                let amount = fluxnode_subsidy(height, block_value, tier as i32, &params.consensus);
                payouts.push(FluxnodePayout {
                    tier,
                    outpoint,
                    script_pubkey,
                    amount,
                });
            }
        }
        Ok(payouts)
    }

    pub fn deterministic_fluxnode_payouts(
        &self,
        height: i32,
        params: &ChainParams,
    ) -> Result<Vec<(u8, OutPoint, Vec<u8>, i64)>, ChainStateError> {
        Ok(self
            .expected_fluxnode_payouts(height, params)?
            .into_iter()
            .map(|payout| {
                (
                    payout.tier,
                    payout.outpoint,
                    payout.script_pubkey,
                    payout.amount,
                )
            })
            .collect())
    }

    fn check_deterministic_fluxnode_payouts(
        &self,
        coinbase: &Transaction,
        height: i32,
        params: &ChainParams,
    ) -> Result<Vec<OutPoint>, ChainStateError> {
        let payouts = self.expected_fluxnode_payouts(height, params)?;
        let mut tiers_present = [false; 3];
        for payout in &payouts {
            if (1..=3).contains(&payout.tier) {
                tiers_present[(payout.tier - 1) as usize] = true;
            }
        }
        let check_dev_fund =
            network_upgrade_active(height, &params.consensus.upgrades, UpgradeIndex::Pon);
        if payouts.is_empty() && !check_dev_fund {
            return Ok(Vec::new());
        }

        let mut remainder = block_subsidy(height, &params.consensus);
        for payout in &payouts {
            remainder = remainder
                .checked_sub(payout.amount)
                .ok_or(ChainStateError::ValueOutOfRange)?;
        }

        let dev_fund_script = if check_dev_fund {
            Some(
                address_to_script_pubkey(params.funding.dev_fund_address, params.network).map_err(
                    |_| {
                        ChainStateError::Validation(ValidationError::InvalidTransaction(
                            "invalid dev fund address",
                        ))
                    },
                )?,
            )
        } else {
            None
        };

        let mut approved = vec![false; payouts.len()];
        let mut used_outputs = vec![false; coinbase.vout.len()];
        let mut dev_fund_paid = false;

        for (idx, out) in coinbase.vout.iter().enumerate() {
            for (payout_idx, payout) in payouts.iter().enumerate() {
                if approved[payout_idx] {
                    continue;
                }
                if out.value == payout.amount && out.script_pubkey == payout.script_pubkey {
                    approved[payout_idx] = true;
                    used_outputs[idx] = true;
                    break;
                }
            }

            if check_dev_fund && !dev_fund_paid && !used_outputs[idx] {
                if let Some(script) = dev_fund_script.as_ref() {
                    if &out.script_pubkey == script && out.value >= remainder {
                        dev_fund_paid = true;
                    }
                }
            }
        }

        if check_dev_fund && !dev_fund_paid {
            let min_dev = min_dev_fund_amount(height, &params.consensus);
            let dev_outputs = dev_fund_script
                .as_ref()
                .map(|script| {
                    coinbase
                        .vout
                        .iter()
                        .enumerate()
                        .filter(|(_, out)| &out.script_pubkey == script)
                        .map(|(idx, out)| {
                            let used = used_outputs.get(idx).copied().unwrap_or(false);
                            (idx, out.value, used)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            fluxd_log::log_warn!(
                "dev fund remainder check failed at height {}: remainder={} min_dev={} tiers_present={:?} payouts={} dev_outputs={:?}",
                height,
                remainder,
                min_dev,
                tiers_present,
                payouts.len(),
                dev_outputs
            );
            return Err(ChainStateError::Validation(
                ValidationError::InvalidTransaction("coinbase missing dev fund remainder"),
            ));
        }

        if approved.iter().any(|ok| !ok) {
            let missing = payouts
                .iter()
                .enumerate()
                .filter(|(idx, _)| !approved.get(*idx).copied().unwrap_or(false))
                .map(|(_, payout)| {
                    (
                        payout.tier,
                        payout.amount,
                        outpoint_to_string(&payout.outpoint),
                        bytes_to_hex(&payout.script_pubkey),
                    )
                })
                .collect::<Vec<_>>();
            let coinbase_outputs = coinbase
                .vout
                .iter()
                .enumerate()
                .map(|(idx, out)| (idx, out.value, bytes_to_hex(&out.script_pubkey)))
                .collect::<Vec<_>>();
            fluxd_log::log_warn!(
                "deterministic fluxnode payout mismatch at height {}: missing={:?} coinbase_vout={:?}",
                height, missing, coinbase_outputs
            );
            return Err(ChainStateError::Validation(
                ValidationError::InvalidTransaction(
                    "coinbase missing deterministic fluxnode payout",
                ),
            ));
        }

        Ok(payouts.into_iter().map(|p| p.outpoint).collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_block(
        &self,
        block: &Block,
        height: i32,
        params: &ChainParams,
        flags: &ValidationFlags,
        prevalidated: bool,
        txids: Option<&[Hash256]>,
        connect_metrics: Option<&ConnectMetrics>,
        block_bytes: Option<&[u8]>,
        block_location: Option<FileLocation>,
    ) -> Result<WriteBatch, ChainStateError> {
        self.connect_block_inner(
            block,
            height,
            params,
            flags,
            prevalidated,
            txids,
            None,
            connect_metrics,
            block_bytes,
            block_location,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_block_with_preverified(
        &self,
        block: &Block,
        height: i32,
        params: &ChainParams,
        flags: &ValidationFlags,
        prevalidated: bool,
        txids: Option<&[Hash256]>,
        preverified_fluxnode_sigs: Option<&PreverifiedFluxnodeSigs>,
        connect_metrics: Option<&ConnectMetrics>,
        block_bytes: Option<&[u8]>,
        block_location: Option<FileLocation>,
    ) -> Result<WriteBatch, ChainStateError> {
        self.connect_block_inner(
            block,
            height,
            params,
            flags,
            prevalidated,
            txids,
            preverified_fluxnode_sigs,
            connect_metrics,
            block_bytes,
            block_location,
            false,
        )
    }

    /// Fully validates a candidate block proposal (e.g. `getblocktemplate` `proposal` mode)
    /// without mutating flatfiles, header cache, or persistent storage.
    pub fn validate_block_proposal(
        &self,
        block: &Block,
        height: i32,
        params: &ChainParams,
        flags: &ValidationFlags,
        block_bytes: Option<&[u8]>,
    ) -> Result<(), ChainStateError> {
        self.connect_block_inner(
            block,
            height,
            params,
            flags,
            false,
            None,
            None,
            None,
            block_bytes,
            None,
            true,
        )
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    fn connect_block_inner(
        &self,
        block: &Block,
        height: i32,
        params: &ChainParams,
        flags: &ValidationFlags,
        prevalidated: bool,
        txids: Option<&[Hash256]>,
        preverified_fluxnode_sigs: Option<&PreverifiedFluxnodeSigs>,
        connect_metrics: Option<&ConnectMetrics>,
        block_bytes: Option<&[u8]>,
        block_location: Option<FileLocation>,
        dry_run: bool,
    ) -> Result<WriteBatch, ChainStateError> {
        let consensus = &params.consensus;
        let mut batch = WriteBatch::new();
        let header_entry = self.insert_header(&block.header, consensus, &mut batch)?;
        if header_entry.height != height {
            return Err(ChainStateError::InvalidHeader(
                "block height does not match header index",
            ));
        }

        if let Some(best) = self.index.best_block()? {
            if block.header.prev_block != best.hash {
                return Err(ChainStateError::InvalidHeader(
                    "block does not extend best block tip",
                ));
            }
        } else if height != 0 {
            return Err(ChainStateError::InvalidHeader(
                "missing best block for non-genesis height",
            ));
        }

        let block_hash = block.header.hash();
        let skip_expensive_checks = flags.assume_valid_checkpoints
            && !dry_run
            && self.is_checkpoint_ancestor(&block_hash, height, consensus)?;
        let run_script_checks = flags.check_script && !skip_expensive_checks;
        // When `prune_undo` is enabled and this block sits strictly beyond the reorg
        // window behind the synced header tip, `prune_block_undo` will discard its undo
        // metadata well before reaching tip. Skipping undo serialization and flatfile
        // appends during historical IBD eliminates tens of GiB of dead SSD writes while
        // preserving full undo records across the active reorg window.
        let keep_undo_window = max_reorg_depth(height as i64).max(288) as i32 + 16;
        let best_header_height = self
            .index
            .best_header()?
            .map(|tip| tip.height)
            .unwrap_or(height);
        let store_undo = !self.options.prune_undo
            || height >= best_header_height.saturating_sub(keep_undo_window);

        let txids_owned = if !prevalidated {
            if skip_expensive_checks && flags.check_shielded {
                let mut effective_flags = flags.clone();
                effective_flags.check_shielded = false;
                Some(validate_block_with_txids(
                    block,
                    height,
                    consensus,
                    &effective_flags,
                )?)
            } else {
                Some(validate_block_with_txids(block, height, consensus, flags)?)
            }
        } else if txids.is_some() {
            None
        } else {
            Some(
                block
                    .transactions
                    .iter()
                    .map(|tx| tx.txid())
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };
        let txids: &[Hash256] = if !prevalidated {
            txids_owned
                .as_ref()
                .ok_or(ChainStateError::CorruptIndex(
                    "transaction id cache missing",
                ))?
                .as_slice()
        } else if let Some(txids) = txids {
            if txids.len() != block.transactions.len() {
                return Err(ChainStateError::CorruptIndex(
                    "transaction id cache mismatch",
                ));
            }
            txids
        } else {
            txids_owned
                .as_ref()
                .ok_or(ChainStateError::CorruptIndex(
                    "transaction id cache missing",
                ))?
                .as_slice()
        };
        let mut pon_sig_time = Duration::ZERO;
        let mut pon_sig_blocks = 0u64;
        if block.header.is_pon()
            && network_upgrade_active(height, &consensus.upgrades, UpgradeIndex::Pon)
        {
            let pon_sig_start = Instant::now();
            if pon_validation::is_pon_signature_bypass(&block.header, consensus) {
                pon_validation::validate_pon_signature(&block.header, consensus, &[])?;
            } else {
                let operator_pubkey = self
                    .operator_pubkey_bytes(&block.header.nodes_collateral)?
                    .ok_or(ChainStateError::InvalidHeader(
                        "missing fluxnode entry for pon signature",
                    ))?;
                pon_validation::validate_pon_signature(
                    &block.header,
                    consensus,
                    operator_pubkey.as_ref(),
                )?;
            }
            pon_sig_time = pon_sig_start.elapsed();
            pon_sig_blocks = 1;
        }
        check_coinbase_funding(&block.transactions[0], height, params)?;
        let payout_start = Instant::now();
        let paid_fluxnodes =
            self.check_deterministic_fluxnode_payouts(&block.transactions[0], height, params)?;
        let payout_time = payout_start.elapsed();

        let mut utxo_stats = self.utxo_stats_or_compute()?;
        let mut value_pools = self.value_pools_or_compute()?;
        let mut utxos_created = 0u64;
        let mut utxos_spent = 0u64;
        let mut value_created = 0i64;
        let mut value_spent = 0i64;
        let mut sprout_pool_delta = 0i64;
        let mut sapling_pool_delta = 0i64;

        let mut utxo_time = Duration::ZERO;
        let mut index_time = Duration::ZERO;
        let mut anchor_time = Duration::ZERO;
        let mut flatfile_time = Duration::ZERO;
        let mut utxo_get_us = 0u64;
        let mut utxo_get_ops = 0u64;
        let mut utxo_put_us = 0u64;
        let mut utxo_put_ops = 0u64;
        let mut utxo_delete_us = 0u64;
        let mut utxo_delete_ops = 0u64;
        let mut spent_index_ops = 0u64;
        let mut address_index_inserts = 0u64;
        let mut address_index_deletes = 0u64;
        let mut address_delta_inserts = 0u64;
        let mut tx_index_ops = 0u64;
        let mut header_index_ops = 0u64;
        let mut timestamp_index_ops = 0u64;
        let mut undo_encode_us = 0u64;
        let mut undo_bytes_total = 0u64;
        let mut undo_append_us = 0u64;
        let mut utxo_cache_stats = UtxoCacheStats::default();
        let (prev_sprout_root, prev_sprout_tree, prev_sapling_root, prev_sapling_tree) =
            self.shielded_cache_snapshot()?;
        let mut sprout_tree: Option<SproutTree> = None;
        let mut sapling_tree: Option<SaplingTree> = None;
        let mut undo = BlockUndo {
            prev_sprout_tree,
            prev_sapling_tree,
            spent: Vec::new(),
            fluxnode: Vec::new(),
            fluxnode_extra: Vec::new(),
            fluxnode_delegates: Vec::new(),
        };
        let mut seen_sprout_nullifiers = HashSet::new();
        let mut seen_sapling_nullifiers = HashSet::new();
        let estimated_inputs = block
            .transactions
            .iter()
            .skip(1)
            .map(|tx| tx.vin.len())
            .sum::<usize>();
        let estimated_outputs = block
            .transactions
            .iter()
            .map(|tx| tx.vout.len())
            .sum::<usize>();
        let capture_filter_scripts =
            self.options.block_filter_index && !dry_run && !(store_undo || run_script_checks);
        let mut filter_spent_scripts: Vec<Vec<u8>> = if capture_filter_scripts {
            Vec::with_capacity(estimated_inputs)
        } else {
            Vec::new()
        };
        batch.reserve(
            estimated_inputs
                .saturating_mul(4)
                .saturating_add(estimated_outputs.saturating_mul(4))
                .saturating_add(block.transactions.len())
                .saturating_add(64),
        );
        let mut created_utxos: HashMap<OutPointKey, CreatedUtxo, FastKeyBuildHasher> =
            HashMap::with_capacity_and_hasher(estimated_outputs, FastKeyBuildHasher::default());
        let mut spent_outpoints: HashSet<OutPointKey, FastKeyBuildHasher> =
            HashSet::with_capacity_and_hasher(estimated_inputs, FastKeyBuildHasher::default());
        let mut block_script_checks: Vec<ScriptCheck> = Vec::new();
        let branch_id = current_epoch_branch_id(height, &consensus.upgrades);
        let flux_rebrand_active =
            network_upgrade_active(height, &consensus.upgrades, UpgradeIndex::Flux);
        let mut total_fees = 0i64;
        let mut fluxnode_operator_pubkeys: HashMap<OutPoint, Vec<u8>> = HashMap::new();
        let mut fluxnode_sig_checks: Vec<FluxnodeSigCheck> = Vec::new();
        let mut fluxnode_start_meta: HashMap<OutPoint, FluxnodeStartMeta> = HashMap::new();
        let mut initial_confirmed_in_block: HashSet<OutPointKey> = HashSet::new();
        let mut update_confirmed_in_block: HashSet<OutPointKey> = HashSet::new();
        let mut fluxnode_before: HashMap<OutPointKey, (OutPoint, Option<FluxnodeRecord>)> =
            HashMap::new();
        let mut delegate_before: HashMap<OutPointKey, (OutPoint, Option<Vec<u8>>)> = HashMap::new();
        let mut fluxnode_overlay: HashMap<OutPointKey, Option<FluxnodeRecord>> = HashMap::new();
        let mut fluxnode_tx_time = Duration::ZERO;
        let mut fluxnode_tx_count = 0u64;
        let mut fluxnode_sig_time = Duration::ZERO;
        let mut preverified_fluxnode_sig_checks = 0u64;
        // BIP 30: reject blocks containing transactions that would overwrite
        // an older transaction that still has unspent outputs (C++ main.cpp:3870-3875).
        // Batch-probe `utxo_cache` under a single lock and parallelize cold store lookups
        // across CPU cores on larger blocks.
        {
            const BIP30_PARALLEL_THRESHOLD: usize = 16;
            let mut bip30_misses: Vec<OutPointKey> = Vec::new();
            let mut bip30_hit = false;
            if let Ok(mut cache) = self.utxo_cache.lock() {
                for (tx, txid) in block.transactions.iter().zip(txids.iter()) {
                    for (out_index, output) in tx.vout.iter().enumerate() {
                        if is_unspendable(&output.script_pubkey) {
                            continue;
                        }
                        let outpoint_key = outpoint_key_bytes(&OutPoint {
                            hash: *txid,
                            index: out_index as u32,
                        });
                        if cache.get(&outpoint_key).is_some() {
                            bip30_hit = true;
                            break;
                        }
                        bip30_misses.push(outpoint_key);
                    }
                    if bip30_hit {
                        break;
                    }
                }
            } else {
                for (tx, txid) in block.transactions.iter().zip(txids.iter()) {
                    for (out_index, output) in tx.vout.iter().enumerate() {
                        if is_unspendable(&output.script_pubkey) {
                            continue;
                        }
                        bip30_misses.push(outpoint_key_bytes(&OutPoint {
                            hash: *txid,
                            index: out_index as u32,
                        }));
                    }
                }
            }
            if bip30_hit {
                return Err(ChainStateError::Validation(ValidationError::InvalidBlock(
                    "bad-txns-BIP30",
                )));
            }
            if bip30_misses.len() >= BIP30_PARALLEL_THRESHOLD {
                bip30_misses.par_iter().try_for_each(|key| {
                    if self.store.get(Column::Utxo, key.as_bytes())?.is_some() {
                        return Err(ChainStateError::Validation(ValidationError::InvalidBlock(
                            "bad-txns-BIP30",
                        )));
                    }
                    Ok(())
                })?;
            } else {
                for key in &bip30_misses {
                    if self.store.get(Column::Utxo, key.as_bytes())?.is_some() {
                        return Err(ChainStateError::Validation(ValidationError::InvalidBlock(
                            "bad-txns-BIP30",
                        )));
                    }
                }
            }
        }

        // Batch-prefetch spent transparent UTXOs before the sequential tx-apply loop:
        // 1. Probe `utxo_cache` under a SINGLE mutex lock (no per-input lock churn).
        // 2. Never insert soon-to-be-spent UTXOs back into `utxo_cache` (avoids evicting live UTXOs).
        // 3. Parallelize cold LSM point lookups + UtxoEntry decoding across CPU cores via Rayon.
        let mut prefetched_utxos: HashMap<OutPointKey, Option<UtxoEntry>, FastKeyBuildHasher> =
            HashMap::with_capacity_and_hasher(estimated_inputs, FastKeyBuildHasher::default());
        if estimated_inputs > 0 {
            const UTXO_PREFETCH_PARALLEL_THRESHOLD: usize = 8;
            let prefetch_start = Instant::now();
            let block_txid_set: HashSet<Hash256, FastKeyBuildHasher> =
                if block.transactions.len() > 2 {
                    let mut set = HashSet::with_capacity_and_hasher(
                        block.transactions.len(),
                        FastKeyBuildHasher::default(),
                    );
                    for txid in txids {
                        set.insert(*txid);
                    }
                    set
                } else {
                    HashSet::with_hasher(FastKeyBuildHasher::default())
                };
            let mut db_miss_keys: Vec<OutPointKey> = Vec::new();
            let mut seen_prefetch: HashSet<OutPointKey, FastKeyBuildHasher> =
                HashSet::with_capacity_and_hasher(estimated_inputs, FastKeyBuildHasher::default());
            let mut cache_hits: Vec<(OutPointKey, Box<[u8]>)> = Vec::new();
            {
                let mut cache_guard = self.utxo_cache.lock().ok();
                for tx in block.transactions.iter().skip(1) {
                    for input in &tx.vin {
                        if block_txid_set.contains(&input.prevout.hash) {
                            continue;
                        }
                        let key = outpoint_key_bytes(&input.prevout);
                        if !seen_prefetch.insert(key) {
                            continue;
                        }
                        if let Some(cache) = cache_guard.as_mut() {
                            if let Some(bytes) = cache.get(&key) {
                                utxo_cache_stats.hits = utxo_cache_stats.hits.saturating_add(1);
                                cache_hits.push((key, Box::from(bytes)));
                                continue;
                            }
                        }
                        utxo_cache_stats.misses = utxo_cache_stats.misses.saturating_add(1);
                        db_miss_keys.push(key);
                    }
                }
            }
            for (key, bytes) in cache_hits {
                let entry = UtxoEntry::decode(&bytes)
                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                prefetched_utxos.insert(key, Some(entry));
            }
            if db_miss_keys.len() >= UTXO_PREFETCH_PARALLEL_THRESHOLD {
                let fetched: Vec<(OutPointKey, Option<UtxoEntry>)> = db_miss_keys
                    .par_iter()
                    .map(
                        |key| -> Result<(OutPointKey, Option<UtxoEntry>), ChainStateError> {
                            let entry = match self.store.get(Column::Utxo, key.as_bytes())? {
                                Some(bytes) => Some(
                                    UtxoEntry::decode(&bytes)
                                        .map_err(|err| StoreError::Backend(err.to_string()))?,
                                ),
                                None => None,
                            };
                            Ok((*key, entry))
                        },
                    )
                    .collect::<Result<Vec<_>, _>>()?;
                for (key, entry) in fetched {
                    prefetched_utxos.insert(key, entry);
                }
            } else {
                for key in db_miss_keys {
                    let entry = match self.store.get(Column::Utxo, key.as_bytes())? {
                        Some(bytes) => Some(
                            UtxoEntry::decode(&bytes)
                                .map_err(|err| StoreError::Backend(err.to_string()))?,
                        ),
                        None => None,
                    };
                    prefetched_utxos.insert(key, entry);
                }
            }
            let elapsed = prefetch_start.elapsed();
            utxo_time += elapsed;
            utxo_get_ops = utxo_get_ops.saturating_add(prefetched_utxos.len() as u64);
            utxo_get_us = utxo_get_us.saturating_add(elapsed.as_micros() as u64);
        }
        let mut block_sigops = 0u32;
        for (index, tx) in block.transactions.iter().enumerate() {
            let is_coinbase = index == 0;
            let txid = txids
                .get(index)
                .copied()
                .ok_or(ChainStateError::CorruptIndex(
                    "transaction id cache mismatch",
                ))?;
            for input in &tx.vin {
                block_sigops = block_sigops.saturating_add(
                    u32::try_from(script_sigop_count(&input.script_sig, false)).unwrap_or(u32::MAX),
                );
            }
            for output in &tx.vout {
                block_sigops = block_sigops.saturating_add(
                    u32::try_from(script_sigop_count(&output.script_pubkey, false))
                        .unwrap_or(u32::MAX),
                );
            }
            if block_sigops > MAX_BLOCK_SIGOPS {
                return Err(ChainStateError::Validation(ValidationError::InvalidBlock(
                    "block sigops limit exceeded",
                )));
            }
            if tx.fluxnode.is_some() {
                let fluxnode_start = Instant::now();
                let preverified = preverified_fluxnode_sigs.and_then(|cache| cache.get(index));
                self.validate_fluxnode_tx_inner(
                    tx,
                    &txid,
                    height,
                    params,
                    &created_utxos,
                    &spent_outpoints,
                    &fluxnode_operator_pubkeys,
                    Some(&mut fluxnode_sig_checks),
                    preverified,
                    &mut preverified_fluxnode_sig_checks,
                    &mut fluxnode_start_meta,
                )?;
                fluxnode_tx_time += fluxnode_start.elapsed();
                fluxnode_tx_count = fluxnode_tx_count.saturating_add(1);
            }
            let tx_value_out = tx_value_out(tx)?;
            let mut tx_value_in = tx_shielded_value_in(tx)?;
            let mut sprout_intermediates: HashMap<Hash256, SproutTree> = HashMap::new();
            sapling_pool_delta = sapling_pool_delta
                .checked_sub(tx.value_balance)
                .ok_or(ChainStateError::ValueOutOfRange)?;

            for joinsplit in &tx.join_splits {
                sprout_pool_delta = sprout_pool_delta
                    .checked_add(joinsplit.vpub_old)
                    .and_then(|value| value.checked_sub(joinsplit.vpub_new))
                    .ok_or(ChainStateError::ValueOutOfRange)?;
                for nullifier in &joinsplit.nullifiers {
                    if !seen_sprout_nullifiers.insert(*nullifier) {
                        return Err(ChainStateError::Validation(
                            ValidationError::InvalidTransaction(
                                "duplicate sprout nullifier in block",
                            ),
                        ));
                    }
                    if self.nullifiers_sprout.contains(nullifier)? {
                        return Err(ChainStateError::Validation(
                            ValidationError::InvalidTransaction("sprout nullifier already spent"),
                        ));
                    }
                }

                let mut tree = match sprout_intermediates.get(&joinsplit.anchor) {
                    Some(tree) => tree.clone(),
                    None => match self.sprout_anchor_tree(&joinsplit.anchor)? {
                        Some(tree) => tree,
                        None => {
                            return Err(ChainStateError::Validation(
                                ValidationError::InvalidTransaction("sprout anchor not found"),
                            ))
                        }
                    },
                };

                for commitment in &joinsplit.commitments {
                    tree.append(crate::shielded::SproutNode::from_hash(commitment))
                        .map_err(|_| {
                            ChainStateError::Validation(ValidationError::InvalidTransaction(
                                "sprout tree append failed",
                            ))
                        })?;
                }

                let next_root = sprout_root_hash(&tree);
                sprout_intermediates.insert(next_root, tree);
            }

            for spend in &tx.shielded_spends {
                if !seen_sapling_nullifiers.insert(spend.nullifier) {
                    return Err(ChainStateError::Validation(
                        ValidationError::InvalidTransaction("duplicate sapling nullifier in block"),
                    ));
                }
                if self.nullifiers_sapling.contains(&spend.nullifier)? {
                    return Err(ChainStateError::Validation(
                        ValidationError::InvalidTransaction("sapling nullifier already spent"),
                    ));
                }
                if !self.sapling_anchor_exists(&spend.anchor)? {
                    return Err(ChainStateError::Validation(
                        ValidationError::InvalidTransaction("sapling anchor not found"),
                    ));
                }
            }

            if !is_coinbase {
                let mut transparent_in = 0i64;
                for (input_index, input) in tx.vin.iter().enumerate() {
                    let outpoint_key = outpoint_key_bytes(&input.prevout);
                    if !spent_outpoints.insert(outpoint_key) {
                        fluxd_log::log_warn!(
                            "missing input for tx {} input {} prevout {}:{} at height {}",
                            hash256_to_hex(&txid),
                            input_index,
                            hash256_to_hex(&input.prevout.hash),
                            input.prevout.index,
                            height
                        );
                        return Err(ChainStateError::MissingInput);
                    }

                    let created = created_utxos.remove(&outpoint_key);
                    let created_in_block = created.is_some();
                    let (entry, address_key) = match created {
                        Some(created) => (created.entry, created.address_key),
                        None => {
                            let entry = match prefetched_utxos.remove(&outpoint_key) {
                                Some(entry) => entry,
                                None => {
                                    let utxo_start = Instant::now();
                                    let entry = self.utxo_entry_for_spend(
                                        outpoint_key,
                                        &mut utxo_cache_stats,
                                    )?;
                                    let elapsed = utxo_start.elapsed();
                                    utxo_time += elapsed;
                                    utxo_get_ops = utxo_get_ops.saturating_add(1);
                                    utxo_get_us =
                                        utxo_get_us.saturating_add(elapsed.as_micros() as u64);
                                    entry
                                }
                            };
                            match entry {
                                Some(entry) => {
                                    let address_key = if self.options.index_address {
                                        crate::address_index::script_hash(&entry.script_pubkey)
                                    } else {
                                        None
                                    };
                                    (entry, address_key)
                                }
                                None => {
                                    fluxd_log::log_warn!(
                                        "missing input for tx {} input {} prevout {}:{} at height {}",
                                        hash256_to_hex(&txid),
                                        input_index,
                                        hash256_to_hex(&input.prevout.hash),
                                        input.prevout.index,
                                        height
                                    );
                                    return Err(ChainStateError::MissingInput);
                                }
                            }
                        }
                    };
                    if self.options.index_spent {
                        spent_index_ops = spent_index_ops.saturating_add(1);
                        let (address_type, address_hash) = spent_address_info(&entry.script_pubkey);
                        self.spent_index.insert(
                            &mut batch,
                            &input.prevout,
                            SpentIndexValue {
                                txid,
                                input_index: input_index as u32,
                                block_height: height as u32,
                                details: Some(SpentIndexDetails {
                                    satoshis: entry.value,
                                    address_type,
                                    address_hash,
                                }),
                            },
                        );
                    }
                    let spent_delta = entry
                        .value
                        .checked_neg()
                        .ok_or(ChainStateError::ValueOutOfRange)?;
                    utxos_spent = utxos_spent
                        .checked_add(1)
                        .ok_or(ChainStateError::ValueOutOfRange)?;
                    value_spent = value_spent
                        .checked_add(entry.value)
                        .ok_or(ChainStateError::ValueOutOfRange)?;
                    if entry.is_coinbase {
                        let spend_height = height as i64 - entry.height as i64;
                        if spend_height < COINBASE_MATURITY as i64 {
                            return Err(ChainStateError::Validation(
                                ValidationError::InvalidTransaction("premature spend of coinbase"),
                            ));
                        }
                        if consensus.coinbase_must_be_protected
                            && !flux_rebrand_active
                            && !tx.vout.is_empty()
                        {
                            return Err(ChainStateError::Validation(
                                ValidationError::InvalidTransaction(
                                    "coinbase spend has transparent outputs",
                                ),
                            ));
                        }
                    }
                    if is_p2sh(&entry.script_pubkey) {
                        block_sigops = block_sigops.saturating_add(
                            u32::try_from(p2sh_sigop_count(
                                &entry.script_pubkey,
                                &input.script_sig,
                            ))
                            .unwrap_or(u32::MAX),
                        );
                        if block_sigops > MAX_BLOCK_SIGOPS {
                            return Err(ChainStateError::Validation(
                                ValidationError::InvalidBlock("block sigops limit exceeded"),
                            ));
                        }
                    }
                    if run_script_checks {
                        let spent_index = undo.spent.len();
                        block_script_checks.push(ScriptCheck {
                            tx_index: index,
                            input_index,
                            spent_index,
                            value: entry.value,
                        });
                    }
                    transparent_in = transparent_in
                        .checked_add(entry.value)
                        .ok_or(ChainStateError::ValueOutOfRange)?;
                    let prevout = input.prevout.clone();
                    if !created_in_block {
                        let utxo_start = Instant::now();
                        self.utxos.delete(&mut batch, &prevout);
                        let elapsed = utxo_start.elapsed();
                        utxo_time += elapsed;
                        utxo_delete_ops = utxo_delete_ops.saturating_add(1);
                        utxo_delete_us = utxo_delete_us.saturating_add(elapsed.as_micros() as u64);
                    }
                    if self.options.index_address {
                        let index_start = Instant::now();
                        if let Some(key) = address_key.as_ref() {
                            if !created_in_block {
                                address_index_deletes = address_index_deletes.saturating_add(1);
                                self.address_index
                                    .delete_with_script_hash(&mut batch, key, &prevout);
                            }
                            address_delta_inserts = address_delta_inserts.saturating_add(1);
                            self.address_deltas.insert_with_prefix(
                                &mut batch,
                                key,
                                height as u32,
                                index as u32,
                                &txid,
                                input_index as u32,
                                true,
                                spent_delta,
                            );
                        }
                        index_time += index_start.elapsed();
                    }
                    if store_undo || run_script_checks {
                        undo.spent.push(SpentOutput {
                            outpoint: prevout,
                            entry,
                        });
                    } else if capture_filter_scripts && !entry.script_pubkey.is_empty() {
                        filter_spent_scripts.push(entry.script_pubkey);
                    }
                }
                tx_value_in = tx_value_in
                    .checked_add(transparent_in)
                    .ok_or(ChainStateError::ValueOutOfRange)?;
                if tx_value_in < tx_value_out {
                    return Err(ChainStateError::ValueOutOfRange);
                }
                let fee = tx_value_in - tx_value_out;
                total_fees = total_fees
                    .checked_add(fee)
                    .ok_or(ChainStateError::ValueOutOfRange)?;
            }

            if let Some(collateral) = fluxnode_collateral(tx) {
                let key = outpoint_key_bytes(collateral);
                if let std::collections::hash_map::Entry::Vacant(e) = fluxnode_before.entry(key) {
                    let prev = self.fluxnode_record(collateral)?;
                    e.insert((collateral.clone(), prev));
                }
                if fluxnode_updates_delegates(tx) && !delegate_before.contains_key(&key) {
                    let prev = self.store.get(Column::FluxnodeDelegates, key.as_bytes())?;
                    delegate_before.insert(key, (collateral.clone(), prev));
                }
                if let Some(update_type) = fluxnode_confirm_update_type(tx) {
                    match update_type {
                        0 => {
                            initial_confirmed_in_block.insert(key);
                        }
                        1 => {
                            update_confirmed_in_block.insert(key);
                        }
                        _ => {}
                    }
                }
            }
            let start_operator = fluxnode_start_operator_pubkey(tx);
            let start_meta_entry = start_operator
                .as_ref()
                .and_then(|(collateral, _)| fluxnode_start_meta.get(collateral).copied());
            if let Some(updated_record) =
                apply_fluxnode_tx(&self.store, &mut batch, tx, height as u32, start_meta_entry)?
            {
                let key = outpoint_key_bytes(&updated_record.collateral);
                fluxnode_overlay.insert(key, Some(updated_record));
            }
            if let Some((collateral, operator_pubkey)) = start_operator {
                fluxnode_operator_pubkeys.insert(collateral, operator_pubkey);
            }

            if !(tx.join_splits.is_empty() && tx.shielded_spends.is_empty()) {
                let anchor_start = Instant::now();
                for joinsplit in &tx.join_splits {
                    for nullifier in &joinsplit.nullifiers {
                        self.nullifiers_sprout.insert(&mut batch, nullifier);
                    }
                }
                for spend in &tx.shielded_spends {
                    self.nullifiers_sapling.insert(&mut batch, &spend.nullifier);
                }
                anchor_time += anchor_start.elapsed();
            }

            if !(tx.join_splits.is_empty() && tx.shielded_outputs.is_empty()) {
                let anchor_start = Instant::now();
                if !tx.join_splits.is_empty() {
                    if sprout_tree.is_none() {
                        sprout_tree = Some(self.shielded_cache_sprout_tree()?);
                    }
                    let sprout_tree = sprout_tree
                        .as_mut()
                        .ok_or(ChainStateError::CorruptIndex("missing sprout tree cache"))?;
                    for joinsplit in &tx.join_splits {
                        for commitment in &joinsplit.commitments {
                            sprout_tree
                                .append(crate::shielded::SproutNode::from_hash(commitment))
                                .map_err(|_| {
                                    ChainStateError::Validation(
                                        ValidationError::InvalidTransaction(
                                            "sprout tree append failed",
                                        ),
                                    )
                                })?;
                        }
                    }
                }
                if !tx.shielded_outputs.is_empty() {
                    if sapling_tree.is_none() {
                        sapling_tree = Some(self.shielded_cache_sapling_tree()?);
                    }
                    let sapling_tree = sapling_tree
                        .as_mut()
                        .ok_or(ChainStateError::CorruptIndex("missing sapling tree cache"))?;
                    for output in &tx.shielded_outputs {
                        let node = sapling_node_from_hash(&output.cm).ok_or(
                            ChainStateError::Validation(ValidationError::InvalidTransaction(
                                "sapling note commitment invalid",
                            )),
                        )?;
                        sapling_tree.append(node).map_err(|_| {
                            ChainStateError::Validation(ValidationError::InvalidTransaction(
                                "sapling tree append failed",
                            ))
                        })?;
                    }
                }
                anchor_time += anchor_start.elapsed();
            }

            for (out_index, output) in tx.vout.iter().enumerate() {
                if is_unspendable(&output.script_pubkey) {
                    continue;
                }
                let outpoint = OutPoint {
                    hash: txid,
                    index: out_index as u32,
                };
                let address_key = if self.options.index_address {
                    crate::address_index::script_hash(&output.script_pubkey)
                } else {
                    None
                };
                let entry = UtxoEntry {
                    value: output.value,
                    script_pubkey: output.script_pubkey.clone(),
                    height: height as u32,
                    is_coinbase,
                };
                utxos_created = utxos_created
                    .checked_add(1)
                    .ok_or(ChainStateError::ValueOutOfRange)?;
                value_created = value_created
                    .checked_add(output.value)
                    .ok_or(ChainStateError::ValueOutOfRange)?;
                if self.options.index_address {
                    let index_start = Instant::now();
                    if let Some(key) = address_key.as_ref() {
                        address_delta_inserts = address_delta_inserts.saturating_add(1);
                        self.address_deltas.insert_with_prefix(
                            &mut batch,
                            key,
                            height as u32,
                            index as u32,
                            &txid,
                            out_index as u32,
                            false,
                            output.value,
                        );
                    }
                    index_time += index_start.elapsed();
                }

                created_utxos.insert(
                    outpoint_key_bytes(&outpoint),
                    CreatedUtxo {
                        outpoint,
                        entry,
                        address_key,
                    },
                );
            }
        }

        for created in created_utxos.values() {
            let utxo_start = Instant::now();
            self.utxos
                .put(&mut batch, &created.outpoint, &created.entry);
            let elapsed = utxo_start.elapsed();
            utxo_time += elapsed;
            utxo_put_ops = utxo_put_ops.saturating_add(1);
            utxo_put_us = utxo_put_us.saturating_add(elapsed.as_micros() as u64);

            if self.options.index_address {
                if let Some(key) = created.address_key.as_ref() {
                    let index_start = Instant::now();
                    address_index_inserts = address_index_inserts.saturating_add(1);
                    self.address_index
                        .insert_with_script_hash(&mut batch, key, &created.outpoint);
                    index_time += index_start.elapsed();
                }
            }
        }

        let fluxnode_sig_checks_count =
            preverified_fluxnode_sig_checks.saturating_add(fluxnode_sig_checks.len() as u64);
        if !fluxnode_sig_checks.is_empty() {
            let sig_start = Instant::now();
            let result = fluxnode_sig_checks
                .par_iter()
                .try_for_each(|check| check.verify());
            fluxnode_sig_time += sig_start.elapsed();
            if let Err(message) = result {
                return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                    message,
                )));
            }
        }

        if run_script_checks && !block_script_checks.is_empty() {
            let script_start = Instant::now();
            // Precompute ZIP 143 / ZIP 243 transaction digests once per overwintered
            // transaction so multi-input blocks verify in O(N) instead of O(N^2).
            let mut tx_has_checks = vec![false; block.transactions.len()];
            for check in &block_script_checks {
                tx_has_checks[check.tx_index] = true;
            }
            let precomputed: Vec<Option<PrecomputedTransactionData>> = block
                .transactions
                .par_iter()
                .enumerate()
                .map(|(tx_index, tx)| {
                    if tx_has_checks[tx_index] && tx.f_overwintered {
                        PrecomputedTransactionData::new(tx).ok()
                    } else {
                        None
                    }
                })
                .collect();
            let result = block_script_checks.par_iter().try_for_each(|check| {
                let tx = &block.transactions[check.tx_index];
                let script_sig = &tx.vin[check.input_index].script_sig;
                let script_pubkey = &undo.spent[check.spent_index].entry.script_pubkey;
                verify_script_with_precomputed(
                    script_sig,
                    script_pubkey,
                    tx,
                    check.input_index,
                    check.value,
                    BLOCK_SCRIPT_VERIFY_FLAGS,
                    branch_id,
                    precomputed[check.tx_index].as_ref(),
                )
                .map_err(|err| (check.tx_index, check.input_index, err))
            });
            if let Some(metrics) = flags.metrics.as_ref() {
                metrics.record_script(script_start.elapsed());
            }
            if let Err((tx_index, input_index, err)) = result {
                if let Ok(txid) = block.transactions[tx_index].txid() {
                    fluxd_log::log_warn!(
                        "script validation failed for tx {} input {}: {}",
                        hash256_to_hex(&txid),
                        input_index,
                        err
                    );
                } else {
                    fluxd_log::log_warn!(
                        "script validation failed for input {}: {}",
                        input_index,
                        err
                    );
                }
                return Err(ChainStateError::Validation(
                    ValidationError::InvalidTransaction("script validation failed"),
                ));
            }
        }

        // Block-end FluxNode 3-state transitions matching C++ `main.cpp:4117-4130` & `Flush()`:
        // 1. Expired Started -> DosProtection (`CheckForExpiredStartTx`)
        // 2. Expired DosProtection -> Deleted (`GetUndoDataForExpiredFluxnodeDosScores`)
        // 3. Expired / transition-invalid / spent Confirmed -> Deleted (`GetUndoDataForExpiredConfirmFluxnodes`)
        // 4. Paid FluxNodes -> update `last_paid_height` ONLY if still Confirmed after step 3.
        self.ensure_fluxnode_payments_cache_loaded()?;
        let (started_to_dos, dos_to_delete, confirmed_to_delete) = {
            let cache = self.fluxnode_payments.lock().map_err(|_| {
                ChainStateError::CorruptIndex("fluxnode payments cache lock poisoned")
            })?;
            let pon_active = network_upgrade_active(height, &consensus.upgrades, UpgradeIndex::Pon);

            // 1. CheckForExpiredStartTx (`fluxnode.cpp:479-508`)
            let start_exp = if pon_active {
                FLUXNODE_START_TX_EXPIRATION_HEIGHT_V2
            } else {
                FLUXNODE_START_TX_EXPIRATION_HEIGHT
            };
            let mut started_to_dos: Vec<FluxnodeRecord> = Vec::new();
            if height >= start_exp {
                let removal_height = (height - start_exp) as u32;
                let min_key = OutPointKey::new(&OutPoint {
                    hash: [0u8; 32],
                    index: 0,
                });
                let max_key = OutPointKey::new(&OutPoint {
                    hash: [0xff; 32],
                    index: u32::MAX,
                });
                for &(_, key) in cache
                    .started_by_start_height
                    .range((removal_height, min_key)..=(removal_height, max_key))
                {
                    if initial_confirmed_in_block.contains(&key) {
                        continue;
                    }
                    if let Some(record) = cache.records_by_outpoint.get(&key) {
                        started_to_dos.push(record.clone());
                    }
                }
            }

            // 2. GetUndoDataForExpiredFluxnodeDosScores (`fluxnode.cpp:205-229`)
            let dos_remove = if pon_active {
                FLUXNODE_DOS_REMOVE_AMOUNT_V2
            } else {
                FLUXNODE_DOS_REMOVE_AMOUNT
            };
            let mut dos_to_delete: Vec<FluxnodeRecord> = Vec::new();
            if height >= dos_remove {
                let undo_height = (height - dos_remove) as u32;
                let min_key = OutPointKey::new(&OutPoint {
                    hash: [0u8; 32],
                    index: 0,
                });
                let max_key = OutPointKey::new(&OutPoint {
                    hash: [0xff; 32],
                    index: u32::MAX,
                });
                let range_start = if pon_active {
                    (0u32, min_key)
                } else {
                    (undo_height, min_key)
                };
                for &(_, key) in cache
                    .dos_by_start_height
                    .range(range_start..=(undo_height, max_key))
                {
                    if let Some(record) = cache.records_by_outpoint.get(&key) {
                        dos_to_delete.push(record.clone());
                    }
                }
            }

            // 3. GetUndoDataForExpiredConfirmFluxnodes (`fluxnode.cpp:231-291`)
            let mut expired_keys: HashSet<OutPointKey> = HashSet::new();
            let mut confirmed_to_delete: Vec<FluxnodeRecord> = Vec::new();

            // 3a. Collateral transition enforcement (`fluxnode.cpp:261-273`)
            if fluxd_fluxnode::validation::should_enforce_new_collateral(height as i64, params) {
                let enforced = fluxd_fluxnode::validation::enforced_tiers(height as i64, params);
                for (&key, record) in &cache.records_by_outpoint {
                    if record.status != FluxnodeStatus::Confirmed {
                        continue;
                    }
                    let tier_enforced = match record.tier {
                        1 => enforced.contains(&fluxd_fluxnode::validation::FluxnodeTier::Cumulus),
                        2 => enforced.contains(&fluxd_fluxnode::validation::FluxnodeTier::Nimbus),
                        3 => enforced.contains(&fluxd_fluxnode::validation::FluxnodeTier::Stratus),
                        _ => false,
                    };
                    if tier_enforced
                        && !fluxnode_collateral_matches_tier(
                            height,
                            record.collateral_value,
                            record.tier,
                            &params.fluxnode,
                        )
                        && expired_keys.insert(key)
                    {
                        confirmed_to_delete.push(record.clone());
                    }
                }
            }

            // 3b. Confirmation timeout (`fluxnode.cpp:276-282`)
            let exp_count = fluxnode_confirm_expiration_count(height, consensus) as i32;
            if height > exp_count {
                let height_to_expire = (height - exp_count) as u32;
                let min_key = OutPointKey::new(&OutPoint {
                    hash: [0u8; 32],
                    index: 0,
                });
                for &(_, key) in cache
                    .confirmed_by_last_confirm
                    .range(..(height_to_expire, min_key))
                {
                    if update_confirmed_in_block.contains(&key) {
                        continue;
                    }
                    if expired_keys.insert(key) {
                        if let Some(record) = cache.records_by_outpoint.get(&key) {
                            confirmed_to_delete.push(record.clone());
                        }
                    }
                }
            }

            // 3c. Spent collateral outpoints (`fluxnode.cpp:285-290`)
            for &spent_key in &spent_outpoints {
                if let Some(record) = cache.records_by_outpoint.get(&spent_key) {
                    if record.status == FluxnodeStatus::Confirmed && expired_keys.insert(spent_key)
                    {
                        confirmed_to_delete.push(record.clone());
                    }
                }
            }

            (started_to_dos, dos_to_delete, confirmed_to_delete)
        };

        for mut record in started_to_dos {
            let key = outpoint_key_bytes(&record.collateral);
            fluxnode_before
                .entry(key)
                .or_insert_with(|| (record.collateral.clone(), Some(record.clone())));
            record.status = FluxnodeStatus::DosProtection;
            batch.put(Column::Fluxnode, key.as_bytes(), record.encode());
            fluxnode_overlay.insert(key, Some(record));
        }

        for record in dos_to_delete {
            let key = outpoint_key_bytes(&record.collateral);
            fluxnode_before
                .entry(key)
                .or_insert_with(|| (record.collateral.clone(), Some(record)));
            batch.delete(Column::Fluxnode, key.as_bytes());
            fluxnode_overlay.insert(key, None);
        }

        for record in confirmed_to_delete {
            let key = outpoint_key_bytes(&record.collateral);
            fluxnode_before
                .entry(key)
                .or_insert_with(|| (record.collateral.clone(), Some(record)));
            batch.delete(Column::Fluxnode, key.as_bytes());
            fluxnode_overlay.insert(key, None);
        }

        // 4. Update paid nodes ONLY if still present in Confirmed state after step 3 (`fluxnode.cpp:1308-1314`).
        if !paid_fluxnodes.is_empty() {
            for collateral in &paid_fluxnodes {
                let key = outpoint_key_bytes(collateral);
                let current = match fluxnode_overlay.get(&key) {
                    Some(opt) => opt.clone(),
                    None => self.fluxnode_record(collateral)?,
                };
                let Some(mut record) = current else {
                    // Node was expired or had its collateral spent in this same block.
                    continue;
                };
                if record.status != FluxnodeStatus::Confirmed {
                    continue;
                }
                if let std::collections::hash_map::Entry::Vacant(e) = fluxnode_before.entry(key) {
                    let prev = self.fluxnode_record(collateral)?;
                    e.insert((collateral.clone(), prev));
                }
                record.last_paid_height = height as u32;
                batch.put(Column::Fluxnode, key.as_bytes(), record.encode());
                fluxnode_overlay.insert(key, Some(record));
            }
        }

        for (collateral, prev) in fluxnode_before.into_values() {
            undo.fluxnode_extra.push(FluxnodeUndo { collateral, prev });
        }
        for (collateral, prev) in delegate_before.into_values() {
            undo.fluxnode_delegates
                .push(FluxnodeDelegateUndo { collateral, prev });
        }

        let anchor_finalize_start = Instant::now();
        let (sprout_root, sprout_changed) = match sprout_tree.as_ref() {
            Some(tree) => {
                let root = sprout_root_hash(tree);
                (root, root != prev_sprout_root)
            }
            None => (prev_sprout_root, false),
        };
        let (sapling_root, sapling_changed) = match sapling_tree.as_ref() {
            Some(tree) => {
                let root = sapling_root_hash(tree);
                (root, root != prev_sapling_root)
            }
            None => (prev_sapling_root, false),
        };
        if network_upgrade_active(height, &consensus.upgrades, UpgradeIndex::Acadia)
            && block.header.final_sapling_root != sapling_root
        {
            return Err(ChainStateError::Validation(ValidationError::InvalidBlock(
                "sapling root mismatch",
            )));
        }

        if sprout_changed {
            let tree = sprout_tree
                .as_ref()
                .ok_or(ChainStateError::CorruptIndex("missing sprout tree state"))?;
            let sprout_bytes = sprout_tree_to_bytes(tree)
                .map_err(|_| ChainStateError::CorruptIndex("invalid sprout tree"))?;
            self.anchors_sprout
                .insert(&mut batch, &sprout_root, sprout_bytes.clone());
            batch.put(Column::Meta, SPROUT_TREE_KEY, sprout_bytes);
        } else if height == 0 {
            batch.put(Column::Meta, SPROUT_TREE_KEY, undo.prev_sprout_tree.clone());
        }
        if sapling_changed {
            let tree = sapling_tree
                .as_ref()
                .ok_or(ChainStateError::CorruptIndex("missing sapling tree state"))?;
            let sapling_bytes = sapling_tree_to_bytes(tree)
                .map_err(|_| ChainStateError::CorruptIndex("invalid sapling tree"))?;
            self.anchors_sapling
                .insert(&mut batch, &sapling_root, Vec::new());
            batch.put(Column::Meta, SAPLING_TREE_KEY, sapling_bytes);
        } else if height == 0 {
            batch.put(
                Column::Meta,
                SAPLING_TREE_KEY,
                undo.prev_sapling_tree.clone(),
            );
        }
        anchor_time += anchor_finalize_start.elapsed();

        // Validate coinbase subsidy, UTXO stats, and shielded value pools BEFORE any flatfile writes
        // so rejected blocks and dry-run proposals never append orphaned data to disk.
        let block_value = block_subsidy(height, consensus);
        let exchange_fund = exchange_fund_amount(height, &params.funding);
        let foundation_fund = foundation_fund_amount(height, &params.funding);
        let swap_pool = swap_pool_amount(height as i64, &params.swap_pool);
        let coinbase_value = tx_value_out(&block.transactions[0])?;
        let max_reward = block_value
            .checked_add(total_fees)
            .and_then(|value| value.checked_add(exchange_fund))
            .and_then(|value| value.checked_add(foundation_fund))
            .and_then(|value| value.checked_add(swap_pool))
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if height > 2 && coinbase_value > max_reward {
            return Err(ChainStateError::Validation(ValidationError::InvalidBlock(
                "coinbase pays too much",
            )));
        }

        utxo_stats.txouts = utxo_stats
            .txouts
            .checked_add(utxos_created)
            .and_then(|value| value.checked_sub(utxos_spent))
            .ok_or(ChainStateError::CorruptIndex("utxo stats mismatch"))?;
        utxo_stats.total_amount = utxo_stats
            .total_amount
            .checked_add(value_created)
            .and_then(|value| value.checked_sub(value_spent))
            .ok_or(ChainStateError::ValueOutOfRange)?;
        batch.put(Column::Meta, UTXO_STATS_KEY, utxo_stats.encode());

        value_pools.sprout = value_pools
            .sprout
            .checked_add(sprout_pool_delta)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        value_pools.sapling = value_pools
            .sapling
            .checked_add(sapling_pool_delta)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if value_pools.sprout < 0 || value_pools.sapling < 0 {
            return Err(ChainStateError::Validation(ValidationError::InvalidBlock(
                "negative shielded value pool",
            )));
        }
        batch.put(Column::Meta, VALUE_POOLS_KEY, value_pools.encode());

        if dry_run {
            return Ok(batch);
        }

        let (location, block_file_len) = match block_location {
            Some(location) => {
                if location.len == 0 {
                    return Err(ChainStateError::InvalidHeader(
                        "invalid block file location",
                    ));
                }
                if let Some(bytes) = block_bytes {
                    let expected_len = usize::try_from(location.len)
                        .map_err(|_| ChainStateError::ValueOutOfRange)?;
                    if bytes.len() != expected_len {
                        return Err(ChainStateError::CorruptIndex("block bytes length mismatch"));
                    }
                }
                let block_file_len = location
                    .offset
                    .checked_add(4)
                    .and_then(|value| value.checked_add(location.len as u64))
                    .ok_or(ChainStateError::ValueOutOfRange)?;
                (location, block_file_len)
            }
            None => {
                let encoded_block_bytes = if block_bytes.is_none() {
                    Some(block.consensus_encode()?)
                } else {
                    None
                };
                let block_bytes = block_bytes
                    .or(encoded_block_bytes.as_deref())
                    .ok_or(ChainStateError::CorruptIndex("block bytes missing"))?;
                let flatfile_start = Instant::now();
                let location = self.blocks.append(block_bytes)?;
                flatfile_time += flatfile_start.elapsed();
                let block_file_len = location
                    .offset
                    .checked_add(4)
                    .and_then(|value| value.checked_add(location.len as u64))
                    .ok_or(ChainStateError::ValueOutOfRange)?;
                (location, block_file_len)
            }
        };
        self.update_flatfile_meta(
            &mut batch,
            FlatFileKind::Blocks,
            location.file_id,
            block_file_len,
            height,
            block.header.time,
        )?;
        let block_hash = block.header.hash();
        if self.options.index_timestamp {
            let mut logical_ts = block.header.time;
            if block.header.prev_block != [0u8; 32] {
                match self.block_logical_time(&block.header.prev_block) {
                    Ok(Some(prev_ts)) => {
                        if logical_ts <= prev_ts {
                            logical_ts = prev_ts.saturating_add(1);
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        fluxd_log::log_warn!(
                            "failed to read previous block logical timestamp: {}",
                            err
                        );
                    }
                }
            }
            let mut ts_key = Vec::with_capacity(36);
            ts_key.extend_from_slice(&logical_ts.to_be_bytes());
            ts_key.extend_from_slice(&block_hash);
            timestamp_index_ops = timestamp_index_ops.saturating_add(1);
            batch.put(Column::TimestampIndex, ts_key, Vec::new());
            timestamp_index_ops = timestamp_index_ops.saturating_add(1);
            batch.put(
                Column::BlockTimestamp,
                block_hash.to_vec(),
                logical_ts.to_be_bytes().to_vec(),
            );
        }
        if self.options.store_block_headers {
            timestamp_index_ops = timestamp_index_ops.saturating_add(1);
            batch.put(
                Column::BlockHeader,
                block_hash.to_vec(),
                block.header.consensus_encode(),
            );
        }

        if self.options.index_tx {
            let index_start = Instant::now();
            for (index, txid) in txids.iter().enumerate() {
                let tx_location = TxLocation {
                    block: location,
                    index: index as u32,
                };
                tx_index_ops = tx_index_ops.saturating_add(1);
                self.tx_index.insert(&mut batch, txid, tx_location);
            }
            index_time += index_start.elapsed();
        }

        if self.options.block_filter_index {
            let index_start = Instant::now();
            let prev_filter_header = if height == 0 || block.header.prev_block == [0u8; 32] {
                Some([0u8; 32])
            } else {
                self.block_filter_header(&block.header.prev_block)?
                    .map(|(_, header)| header)
            };
            if let Some(prev_header) = prev_filter_header {
                let spent_slices: Vec<&[u8]> = if capture_filter_scripts {
                    filter_spent_scripts.iter().map(Vec::as_slice).collect()
                } else {
                    undo.spent
                        .iter()
                        .map(|spent| spent.entry.script_pubkey.as_slice())
                        .collect()
                };
                let filter = crate::gcs_filter::BasicBlockFilter::from_block_with_script_slices(
                    &block_hash,
                    block,
                    &spent_slices,
                );
                let filter_hash = filter.filter_hash();
                let filter_header =
                    crate::gcs_filter::compute_filter_header(&filter_hash, &prev_header);
                let header_record =
                    crate::gcs_filter::encode_filter_header_record(&filter_hash, &filter_header);
                batch.put(Column::BlockFilter, block_hash, filter.content);
                batch.put(Column::BlockFilterHeader, block_hash, header_record);
            } else {
                fluxd_log::log_warn!(
                    "missing previous block filter header at height {} (prev {}); run --reindex-blockfilterindex to rebuild compact block filters",
                    height,
                    hash256_to_hex(&block.header.prev_block),
                );
            }
            index_time += index_start.elapsed();
        }

        let mut entry = header_entry;
        entry.status = status_without_compact_header(status_with_block(entry.status));
        let index_start = Instant::now();
        header_index_ops = header_index_ops.saturating_add(1);
        self.index.put_header(&mut batch, &block_hash, &entry);
        header_index_ops = header_index_ops.saturating_add(1);
        self.index.set_best_block(&mut batch, &block_hash);
        header_index_ops = header_index_ops.saturating_add(1);
        self.index.set_height_hash(&mut batch, height, &block_hash);
        index_time += index_start.elapsed();

        let undo_location = if store_undo {
            let undo_encode_start = Instant::now();
            let undo_bytes = undo.encode_with_checksum(&block.header.prev_block);
            undo_encode_us =
                undo_encode_us.saturating_add(undo_encode_start.elapsed().as_micros() as u64);
            undo_bytes_total = undo_bytes_total.saturating_add(undo_bytes.len() as u64);
            let undo_flatfile_start = Instant::now();
            let undo_location = self.undo.append(&undo_bytes)?;
            let undo_append_elapsed = undo_flatfile_start.elapsed();
            flatfile_time += undo_append_elapsed;
            undo_append_us = undo_append_us.saturating_add(undo_append_elapsed.as_micros() as u64);
            let undo_file_len = undo_location
                .offset
                .checked_add(4)
                .and_then(|value| value.checked_add(undo_location.len as u64))
                .ok_or(ChainStateError::ValueOutOfRange)?;
            self.update_flatfile_meta(
                &mut batch,
                FlatFileKind::Undo,
                undo_location.file_id,
                undo_file_len,
                height,
                block.header.time,
            )?;
            batch.put(
                Column::BlockUndo,
                block_hash.to_vec(),
                undo_location.encode(),
            );
            Some(undo_location)
        } else {
            None
        };

        batch.put(
            Column::BlockIndex,
            block_hash.to_vec(),
            BlockIndexEntry {
                block: location,
                undo: undo_location,
                tx_count: block.transactions.len() as u32,
                status: if undo_location.is_some() {
                    STATUS_HAVE_DATA | STATUS_HAVE_UNDO
                } else {
                    STATUS_HAVE_DATA
                },
            }
            .encode(),
        );
        self.prune_block_undo(height, &mut batch)?;

        if let Some(metrics) = connect_metrics {
            metrics.record_block(&ConnectMetricsDelta {
                utxo_us: utxo_time.as_micros() as u64,
                index_us: index_time.as_micros() as u64,
                anchor_us: anchor_time.as_micros() as u64,
                flatfile_us: flatfile_time.as_micros() as u64,
                utxo_get_us,
                utxo_get_ops,
                utxo_cache_hits: utxo_cache_stats.hits,
                utxo_cache_misses: utxo_cache_stats.misses,
                utxo_put_us,
                utxo_put_ops,
                utxo_delete_us,
                utxo_delete_ops,
                spent_index_ops,
                address_index_inserts,
                address_index_deletes,
                address_delta_inserts,
                tx_index_ops,
                header_index_ops,
                timestamp_index_ops,
                undo_encode_us,
                undo_bytes: undo_bytes_total,
                undo_append_us,
                fluxnode_tx_us: fluxnode_tx_time.as_micros() as u64,
                fluxnode_tx_count,
                fluxnode_sig_us: fluxnode_sig_time.as_micros() as u64,
                fluxnode_sig_checks: fluxnode_sig_checks_count,
                pon_sig_us: pon_sig_time.as_micros() as u64,
                pon_sig_blocks,
                payout_us: payout_time.as_micros() as u64,
                payout_blocks: 1,
            });
        }

        Ok(batch)
    }

    pub fn disconnect_block(&self, hash: &Hash256) -> Result<WriteBatch, ChainStateError> {
        let best_block = self
            .index
            .best_block()?
            .ok_or(ChainStateError::InvalidHeader(
                "missing best block for disconnect",
            ))?;
        if best_block.hash != *hash {
            return Err(ChainStateError::InvalidHeader(
                "block does not match best block tip",
            ));
        }
        let entry = self
            .index
            .get_header(hash)?
            .ok_or(ChainStateError::MissingHeader)?;
        let height_u32 =
            u32::try_from(entry.height).map_err(|_| ChainStateError::ValueOutOfRange)?;
        let location = self
            .block_location(hash)?
            .ok_or(ChainStateError::CorruptIndex("missing block index entry"))?;
        let bytes = self.read_block(location)?;
        let block = Block::consensus_decode(&bytes)
            .map_err(|_| ChainStateError::CorruptIndex("invalid block bytes"))?;
        let mut undo = self.block_undo(hash, &block.header.prev_block)?.ok_or(
            ChainStateError::CorruptIndex("missing block undo entry; resync required"),
        )?;

        let mut batch = WriteBatch::new();
        let mut utxo_stats = self.utxo_stats_or_compute()?;
        let mut value_pools = self.value_pools_or_compute()?;
        let (sprout_pool_delta, sapling_pool_delta) = value_pool_deltas(&block)?;
        let mut utxos_removed = 0u64;
        let mut utxos_restored = 0u64;
        let mut value_removed = 0i64;
        let mut value_restored = 0i64;

        for tx in &block.transactions {
            for joinsplit in &tx.join_splits {
                for nullifier in &joinsplit.nullifiers {
                    self.nullifiers_sprout.remove(&mut batch, nullifier);
                }
            }
            for spend in &tx.shielded_spends {
                self.nullifiers_sapling.remove(&mut batch, &spend.nullifier);
            }
        }

        for entry in undo.fluxnode_extra.iter().rev() {
            let key = outpoint_key_bytes(&entry.collateral);
            match &entry.prev {
                Some(record) => {
                    batch.put(Column::Fluxnode, key.as_bytes(), record.encode());
                }
                None => {
                    batch.delete(Column::Fluxnode, key.as_bytes());
                }
            }
        }
        undo.fluxnode_extra.clear();

        for entry in undo.fluxnode_delegates.iter().rev() {
            let key = outpoint_key_bytes(&entry.collateral);
            match &entry.prev {
                Some(bytes) => {
                    batch.put(Column::FluxnodeDelegates, key.as_bytes(), bytes.as_slice());
                }
                None => {
                    batch.delete(Column::FluxnodeDelegates, key.as_bytes());
                }
            }
        }
        undo.fluxnode_delegates.clear();

        for (tx_index, tx) in block.transactions.iter().enumerate().rev() {
            let txid = tx.txid()?;
            for (output_index, output) in tx.vout.iter().enumerate() {
                if is_unspendable(&output.script_pubkey) {
                    continue;
                }
                let outpoint = OutPoint {
                    hash: txid,
                    index: output_index as u32,
                };
                self.utxos.delete(&mut batch, &outpoint);
                if self.options.index_address {
                    self.address_index
                        .delete(&mut batch, &output.script_pubkey, &outpoint);
                    self.address_deltas.delete(
                        &mut batch,
                        &output.script_pubkey,
                        height_u32,
                        tx_index as u32,
                        &txid,
                        output_index as u32,
                        false,
                    );
                }
                utxos_removed = utxos_removed
                    .checked_add(1)
                    .ok_or(ChainStateError::ValueOutOfRange)?;
                value_removed = value_removed
                    .checked_add(output.value)
                    .ok_or(ChainStateError::ValueOutOfRange)?;
            }
            if self.options.index_tx {
                self.tx_index.delete(&mut batch, &txid);
            }

            if tx_index != 0 {
                for (input_index, input) in tx.vin.iter().enumerate().rev() {
                    let spent = undo
                        .spent
                        .pop()
                        .ok_or(ChainStateError::CorruptIndex("block undo input mismatch"))?;
                    if spent.outpoint != input.prevout {
                        return Err(ChainStateError::CorruptIndex(
                            "block undo outpoint mismatch",
                        ));
                    }
                    if self.options.index_spent {
                        self.spent_index.delete(&mut batch, &spent.outpoint);
                    }
                    if self.options.index_address {
                        self.address_deltas.delete(
                            &mut batch,
                            &spent.entry.script_pubkey,
                            height_u32,
                            tx_index as u32,
                            &txid,
                            input_index as u32,
                            true,
                        );
                    }
                    self.utxos.put(&mut batch, &spent.outpoint, &spent.entry);
                    if self.options.index_address {
                        self.address_index.insert(
                            &mut batch,
                            &spent.entry.script_pubkey,
                            &spent.outpoint,
                        );
                    }
                    utxos_restored = utxos_restored
                        .checked_add(1)
                        .ok_or(ChainStateError::ValueOutOfRange)?;
                    value_restored = value_restored
                        .checked_add(spent.entry.value)
                        .ok_or(ChainStateError::ValueOutOfRange)?;
                }
            }

            if !undo.fluxnode.is_empty() {
                if let Some(collateral) = fluxnode_collateral(tx) {
                    let entry = undo.fluxnode.pop().ok_or(ChainStateError::CorruptIndex(
                        "block undo fluxnode mismatch",
                    ))?;
                    if &entry.collateral != collateral {
                        return Err(ChainStateError::CorruptIndex(
                            "block undo fluxnode collateral mismatch",
                        ));
                    }
                    let key = outpoint_key_bytes(&entry.collateral);
                    match &entry.prev {
                        Some(record) => {
                            batch.put(Column::Fluxnode, key.as_bytes(), record.encode());
                        }
                        None => {
                            batch.delete(Column::Fluxnode, key.as_bytes());
                        }
                    }
                }
            }
        }

        if !undo.spent.is_empty() {
            return Err(ChainStateError::CorruptIndex(
                "block undo has extra spent entries",
            ));
        }
        if !undo.fluxnode.is_empty() {
            return Err(ChainStateError::CorruptIndex(
                "block undo has extra fluxnode entries",
            ));
        }
        if !undo.fluxnode_extra.is_empty() {
            return Err(ChainStateError::CorruptIndex(
                "block undo has extra fluxnode extra entries",
            ));
        }

        if let Some(ts) = self.block_logical_time(hash)? {
            let mut ts_key = Vec::with_capacity(36);
            ts_key.extend_from_slice(&ts.to_be_bytes());
            ts_key.extend_from_slice(hash);
            batch.delete(Column::TimestampIndex, ts_key);
            batch.delete(Column::BlockTimestamp, hash);
        }

        if self.options.block_filter_index
            || self.store.get(Column::BlockFilterHeader, hash)?.is_some()
        {
            batch.delete(Column::BlockFilter, hash);
            batch.delete(Column::BlockFilterHeader, hash);
        }

        let (
            current_sprout_root,
            current_sprout_bytes,
            current_sapling_root,
            current_sapling_bytes,
        ) = self.shielded_cache_snapshot()?;
        let prev_sprout_root = if undo.prev_sprout_tree == current_sprout_bytes {
            current_sprout_root
        } else {
            let prev_sprout_tree = sprout_tree_from_bytes(&undo.prev_sprout_tree)
                .map_err(|_| ChainStateError::CorruptIndex("invalid sprout undo tree"))?;
            sprout_root_hash(&prev_sprout_tree)
        };
        let prev_sapling_root = if undo.prev_sapling_tree == current_sapling_bytes {
            current_sapling_root
        } else {
            let prev_sapling_tree = sapling_tree_from_bytes(&undo.prev_sapling_tree)
                .map_err(|_| ChainStateError::CorruptIndex("invalid sapling undo tree"))?;
            sapling_root_hash(&prev_sapling_tree)
        };

        if prev_sprout_root != current_sprout_root {
            self.anchors_sprout.remove(&mut batch, &current_sprout_root);
            if prev_sprout_root != sprout_empty_root_hash() {
                self.anchors_sprout.insert(
                    &mut batch,
                    &prev_sprout_root,
                    undo.prev_sprout_tree.clone(),
                );
            }
        }
        if prev_sapling_root != current_sapling_root {
            self.anchors_sapling
                .remove(&mut batch, &current_sapling_root);
            if prev_sapling_root != sapling_empty_root_hash() {
                self.anchors_sapling
                    .insert(&mut batch, &prev_sapling_root, Vec::new());
            }
        }
        batch.put(Column::Meta, SPROUT_TREE_KEY, undo.prev_sprout_tree);
        batch.put(Column::Meta, SAPLING_TREE_KEY, undo.prev_sapling_tree);

        self.index.clear_height_hash(&mut batch, entry.height);
        self.index.set_best_block(&mut batch, &entry.prev_hash);
        batch.delete(Column::BlockUndo, hash);
        self.clear_block_index_undo(hash, &mut batch)?;

        utxo_stats.txouts = utxo_stats
            .txouts
            .checked_add(utxos_restored)
            .and_then(|value| value.checked_sub(utxos_removed))
            .ok_or(ChainStateError::CorruptIndex("utxo stats mismatch"))?;
        utxo_stats.total_amount = utxo_stats
            .total_amount
            .checked_sub(value_removed)
            .and_then(|value| value.checked_add(value_restored))
            .ok_or(ChainStateError::ValueOutOfRange)?;
        batch.put(Column::Meta, UTXO_STATS_KEY, utxo_stats.encode());

        value_pools.sprout = value_pools
            .sprout
            .checked_sub(sprout_pool_delta)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        value_pools.sapling = value_pools
            .sapling
            .checked_sub(sapling_pool_delta)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if value_pools.sprout < 0 || value_pools.sapling < 0 {
            return Err(ChainStateError::CorruptIndex(
                "negative shielded value pool",
            ));
        }
        batch.put(Column::Meta, VALUE_POOLS_KEY, value_pools.encode());

        if let Ok(mut cache) = self.header_cache.lock() {
            cache.insert(*hash, entry.clone());
        }

        Ok(batch)
    }

    pub fn set_best_header(&self, hash: &Hash256) -> Result<(), ChainStateError> {
        if self.index.get_header(hash)?.is_none() {
            return Err(ChainStateError::MissingHeader);
        }
        let mut batch = WriteBatch::new();
        self.index.set_best_header(&mut batch, hash);
        self.store.write_batch(&batch)?;
        Ok(())
    }

    /// Rewinds `best_header` to `stop_at` and deletes unbacked blockless compact header hints
    /// (`is_compact_header() && !has_block()`) along the chain from `from_tip` back to `stop_at`
    /// in a single atomic batch via `commit_batch` so the in-memory header cache is also evicted.
    pub fn purge_blockless_compact_chain_and_rewind(
        &self,
        from_tip: &Hash256,
        stop_at: &Hash256,
    ) -> Result<usize, ChainStateError> {
        if self.index.get_header(stop_at)?.is_none() {
            return Err(ChainStateError::MissingHeader);
        }
        let mut batch = WriteBatch::new();
        let mut visited: HashSet<Hash256> = HashSet::new();
        let mut cursor = *from_tip;
        let mut purged = 0usize;
        while cursor != *stop_at && cursor != [0u8; 32] && visited.insert(cursor) {
            let Some(entry) = self.index.get_header(&cursor)? else {
                break;
            };
            let prev = entry.prev_hash;
            if entry.is_compact_header() && !entry.has_block() {
                self.index.delete_header(&mut batch, &cursor);
                batch.delete(Column::BlockHeader, cursor.to_vec());
                purged = purged.saturating_add(1);
            }
            if entry.height <= 0 {
                break;
            }
            cursor = prev;
        }
        self.index.set_best_header(&mut batch, stop_at);
        self.commit_batch(batch)?;
        Ok(purged)
    }

    pub fn commit_batch(&self, batch: WriteBatch) -> Result<(), ChainStateError> {
        let mut sprout_bytes: Option<Vec<u8>> = None;
        let mut sapling_bytes: Option<Vec<u8>> = None;
        let mut utxo_stats_update: Option<Option<UtxoStats>> = None;
        let mut value_pools_update: Option<Option<ValuePools>> = None;
        let mut header_cache_updates: Vec<(Hash256, HeaderEntry)> = Vec::new();
        let mut header_cache_deletes: Vec<Hash256> = Vec::new();
        let mut saw_unconnected_put = false;
        let mut saw_unconnected_delete = false;
        for op in batch.iter() {
            match op {
                WriteOp::Put { column, key, value } => match *column {
                    Column::Meta => {
                        if key.as_slice() == SPROUT_TREE_KEY {
                            sprout_bytes = Some(value.as_slice().to_vec());
                        } else if key.as_slice() == SAPLING_TREE_KEY {
                            sapling_bytes = Some(value.as_slice().to_vec());
                        } else if key.as_slice() == UTXO_STATS_KEY {
                            if let Ok(stats) = UtxoStats::decode(value.as_slice()) {
                                utxo_stats_update = Some(Some(stats));
                            }
                        } else if key.as_slice() == VALUE_POOLS_KEY {
                            if let Ok(pools) = ValuePools::decode(value.as_slice()) {
                                value_pools_update = Some(Some(pools));
                            }
                        }
                    }
                    Column::HeaderIndex => {
                        let value_bytes = value.as_slice();
                        if key.as_slice().len() == 32 {
                            let mut hash = [0u8; 32];
                            hash.copy_from_slice(key.as_slice());
                            let entry = decode_header_entry(value_bytes).map_err(|_| {
                                ChainStateError::CorruptIndex("invalid header index entry in batch")
                            })?;
                            header_cache_updates.push((hash, entry));
                        }
                    }
                    Column::UnconnectedBlock => {
                        saw_unconnected_put = true;
                    }
                    _ => {}
                },
                WriteOp::Delete { column, key } => match *column {
                    Column::Meta => {
                        if key.as_slice() == UTXO_STATS_KEY {
                            utxo_stats_update = Some(None);
                        } else if key.as_slice() == VALUE_POOLS_KEY {
                            value_pools_update = Some(None);
                        }
                    }
                    Column::HeaderIndex => {
                        if key.as_slice().len() == 32 {
                            let mut hash = [0u8; 32];
                            hash.copy_from_slice(key.as_slice());
                            header_cache_deletes.push(hash);
                        }
                    }
                    Column::UnconnectedBlock => {
                        saw_unconnected_delete = true;
                    }
                    _ => {}
                },
            }
        }
        self.store.write_batch(&batch)?;
        if saw_unconnected_put {
            self.has_unconnected_blocks
                .store(true, AtomicOrdering::Release);
        } else if saw_unconnected_delete {
            let remaining = self
                .store
                .has_prefix(Column::UnconnectedBlock, &[])
                .unwrap_or(true);
            self.has_unconnected_blocks
                .store(remaining, AtomicOrdering::Release);
        }
        if let Some(updated) = utxo_stats_update {
            if let Ok(mut cache) = self.utxo_stats_cache.lock() {
                *cache = Some(updated);
            }
        }
        if let Some(updated) = value_pools_update {
            if let Ok(mut cache) = self.value_pools_cache.lock() {
                *cache = Some(updated);
            }
        }
        if sprout_bytes.is_some() || sapling_bytes.is_some() {
            self.update_shielded_cache(sprout_bytes, sapling_bytes)?;
        }
        if !header_cache_updates.is_empty() || !header_cache_deletes.is_empty() {
            if let Ok(mut cache) = self.header_cache.lock() {
                for hash in header_cache_deletes {
                    cache.remove(&hash);
                }
                for (hash, entry) in header_cache_updates {
                    cache.insert(hash, entry);
                }
            }
        }
        let ops = batch.into_ops();
        if let Ok(mut meta_cache) = self.file_meta.lock() {
            let mut next_block_file: Option<u32> = None;
            let mut next_block_len: Option<u64> = None;
            let mut next_undo_file: Option<u32> = None;
            let mut next_undo_len: Option<u64> = None;
            for op in &ops {
                match op {
                    WriteOp::Put { column, key, value } if *column == Column::Meta => {
                        let k = key.as_slice();
                        if let Some(file_id) = parse_block_file_info_key(k) {
                            if let Some(info) = FlatFileInfo::decode(value.as_slice()) {
                                meta_cache.blocks = Some(TrackedFlatFile { file_id, info });
                            }
                        } else if let Some(file_id) = parse_undo_file_info_key(k) {
                            if let Some(info) = FlatFileInfo::decode(value.as_slice()) {
                                meta_cache.undo = Some(TrackedFlatFile { file_id, info });
                            }
                        } else if k == META_BLOCK_FILES_LAST_FILE_KEY {
                            next_block_file =
                                value.as_slice().try_into().ok().map(u32::from_le_bytes);
                        } else if k == META_BLOCK_FILES_LAST_LEN_KEY {
                            next_block_len =
                                value.as_slice().try_into().ok().map(u64::from_le_bytes);
                        } else if k == META_UNDO_FILES_LAST_FILE_KEY {
                            next_undo_file =
                                value.as_slice().try_into().ok().map(u32::from_le_bytes);
                        } else if k == META_UNDO_FILES_LAST_LEN_KEY {
                            next_undo_len =
                                value.as_slice().try_into().ok().map(u64::from_le_bytes);
                        }
                    }
                    WriteOp::Delete { column, key } if *column == Column::Meta => {
                        let k = key.as_slice();
                        if let Some(file_id) = parse_block_file_info_key(k) {
                            if meta_cache.blocks.map(|tracked| tracked.file_id) == Some(file_id) {
                                meta_cache.blocks = None;
                            }
                        } else if let Some(file_id) = parse_undo_file_info_key(k) {
                            if meta_cache.undo.map(|tracked| tracked.file_id) == Some(file_id) {
                                meta_cache.undo = None;
                            }
                        } else if k == META_BLOCK_FILES_LAST_FILE_KEY
                            || k == META_BLOCK_FILES_LAST_LEN_KEY
                        {
                            meta_cache.blocks_high = None;
                        } else if k == META_UNDO_FILES_LAST_FILE_KEY
                            || k == META_UNDO_FILES_LAST_LEN_KEY
                        {
                            meta_cache.undo_high = None;
                        }
                    }
                    _ => {}
                }
            }
            if let (Some(f), Some(l)) = (next_block_file, next_block_len) {
                meta_cache.blocks_high = Some(Some((f, l)));
            } else if next_block_file.is_some() || next_block_len.is_some() {
                meta_cache.blocks_high = None;
            }
            if let (Some(f), Some(l)) = (next_undo_file, next_undo_len) {
                meta_cache.undo_high = Some(Some((f, l)));
            } else if next_undo_file.is_some() || next_undo_len.is_some() {
                meta_cache.undo_high = None;
            }
        }
        let mut fluxnode_updates: Vec<WriteOp> = Vec::new();
        let mut fluxnode_key_updates: Vec<(Hash256, Arc<[u8]>)> = Vec::new();
        let mut fluxnode_key_deletes: Vec<Hash256> = Vec::new();
        if let Ok(mut cache) = self.utxo_cache.lock() {
            for op in ops {
                match op {
                    WriteOp::Put { column, key, value } => {
                        if column == Column::Fluxnode {
                            fluxnode_updates.push(WriteOp::Put { column, key, value });
                            continue;
                        }
                        if column == Column::FluxnodeKey {
                            if key.as_slice().len() == 32 {
                                let mut hash = [0u8; 32];
                                hash.copy_from_slice(key.as_slice());
                                fluxnode_key_updates
                                    .push((hash, Arc::from(value.into_vec().into_boxed_slice())));
                            }
                            continue;
                        }
                        if column != Column::Utxo {
                            continue;
                        }
                        let Some(outpoint_key) = OutPointKey::from_slice(key.as_slice()) else {
                            continue;
                        };
                        cache.insert(outpoint_key, value.into_vec().into_boxed_slice());
                    }
                    WriteOp::Delete { column, key } => {
                        if column == Column::Fluxnode {
                            fluxnode_updates.push(WriteOp::Delete { column, key });
                            continue;
                        }
                        if column == Column::FluxnodeKey {
                            if key.as_slice().len() == 32 {
                                let mut hash = [0u8; 32];
                                hash.copy_from_slice(key.as_slice());
                                fluxnode_key_deletes.push(hash);
                            }
                            continue;
                        }
                        if column != Column::Utxo {
                            continue;
                        }
                        let Some(outpoint_key) = OutPointKey::from_slice(key.as_slice()) else {
                            continue;
                        };
                        cache.remove(&outpoint_key);
                    }
                }
            }
        }
        if !fluxnode_key_updates.is_empty() || !fluxnode_key_deletes.is_empty() {
            if let Ok(mut cache) = self.fluxnode_key_cache.lock() {
                for key in fluxnode_key_deletes {
                    cache.remove(&key);
                }
                for (key, value) in fluxnode_key_updates {
                    cache.insert(key, value);
                }
            }
        }
        if let Ok(mut cache) = self.fluxnode_payments.lock() {
            if cache.initialized {
                for update in fluxnode_updates {
                    match update {
                        WriteOp::Put { key: _, value, .. } => {
                            let Ok(record) = FluxnodeRecord::decode(value.as_slice()) else {
                                return Err(ChainStateError::CorruptIndex(
                                    "invalid fluxnode record bytes in batch",
                                ));
                            };
                            cache.upsert_record(&record);
                        }
                        WriteOp::Delete { key, .. } => {
                            let Some(outpoint_key) = OutPointKey::from_slice(key.as_slice()) else {
                                continue;
                            };
                            cache.remove_outpoint(&outpoint_key);
                        }
                    }
                }
            }
        }
        if self.options.prune_blocks || self.options.prune_undo {
            if let Err(err) = self.prune_flatfiles() {
                fluxd_log::log_warn!("flatfile prune failed: {}", err);
            }
        }
        Ok(())
    }

    fn meta_u32_le(&self, key: &[u8]) -> Result<Option<u32>, ChainStateError> {
        match self.store.get(Column::Meta, key)? {
            Some(bytes) => Ok(bytes.as_slice().try_into().ok().map(u32::from_le_bytes)),
            None => Ok(None),
        }
    }

    fn meta_u64_le(&self, key: &[u8]) -> Result<Option<u64>, ChainStateError> {
        match self.store.get(Column::Meta, key)? {
            Some(bytes) => Ok(bytes.as_slice().try_into().ok().map(u64::from_le_bytes)),
            None => Ok(None),
        }
    }

    /// Flushes and fsyncs active block and undo flatfiles without syncing the KV store.
    pub(crate) fn sync_flatfiles(&self) -> Result<(), ChainStateError> {
        self.blocks.sync()?;
        self.undo.sync()?;
        Ok(())
    }

    /// Persists active block and undo flatfiles and syncs the underlying KV store journal.
    pub fn sync(&self) -> Result<(), ChainStateError> {
        self.sync_flatfiles()?;
        self.store.sync()?;
        Ok(())
    }

    /// Reconciles on-disk block and undo flatfiles with committed DB metadata on startup.
    ///
    /// Truncates uncommitted trailing bytes left by an abrupt crash between flatfile append
    /// and DB commit, and verifies that the active chain tip's block and undo locations fit
    /// within the actual files on disk.
    pub fn recover_flatfiles_on_startup(&self) -> Result<FlatFileRecoveryStats, ChainStateError> {
        let mut stats = FlatFileRecoveryStats::default();
        let snapshot_base = self.validate_snapshot_base()?;

        if let (Some(last_file), Some(last_len)) = (
            self.meta_u32_le(META_BLOCK_FILES_LAST_FILE_KEY)?,
            self.meta_u64_le(META_BLOCK_FILES_LAST_LEN_KEY)?,
        ) {
            stats.block_files_recovered = match self.blocks.truncate_after(last_file, last_len) {
                Ok(n) => n,
                Err(FlatFileError::LengthMismatch) => {
                    return Err(ChainStateError::CorruptIndex(
                        "block flatfile shorter than committed metadata",
                    ));
                }
                Err(err) => return Err(ChainStateError::FlatFile(err)),
            };
        }

        if let (Some(last_file), Some(last_len)) = (
            self.meta_u32_le(META_UNDO_FILES_LAST_FILE_KEY)?,
            self.meta_u64_le(META_UNDO_FILES_LAST_LEN_KEY)?,
        ) {
            stats.undo_files_recovered = match self.undo.truncate_after(last_file, last_len) {
                Ok(n) => n,
                Err(FlatFileError::LengthMismatch) => {
                    return Err(ChainStateError::CorruptIndex(
                        "undo flatfile shorter than committed metadata",
                    ));
                }
                Err(err) => return Err(ChainStateError::FlatFile(err)),
            };
        }

        if let Some(pruned_blocks) = self.meta_u32_le(META_BLOCK_FILES_PRUNED_FILE_KEY)? {
            if pruned_blocks > 0 {
                stats.block_files_recovered = stats
                    .block_files_recovered
                    .saturating_add(self.blocks.remove_files_below(pruned_blocks)?);
            }
        }
        if let Some(pruned_undo) = self.meta_u32_le(META_UNDO_FILES_PRUNED_FILE_KEY)? {
            if pruned_undo > 0 {
                stats.undo_files_recovered = stats
                    .undo_files_recovered
                    .saturating_add(self.undo.remove_files_below(pruned_undo)?);
            }
        }

        // A committed snapshot publishes a tip with no local flatfile. The very next
        // block must have a normal, intact local index and data location.
        if let Some(tip) = self
            .best_block()?
            .filter(|tip| Some(tip.hash) != snapshot_base)
        {
            let entry = self
                .block_index_entry(&tip.hash)?
                .ok_or(ChainStateError::CorruptIndex(
                    "missing block index entry for best tip",
                ))?;
            if (entry.status & STATUS_HAVE_DATA) == 0 || !self.blocks.location_fits(entry.block)? {
                return Err(ChainStateError::CorruptIndex(
                    "best tip block flatfile location out of bounds",
                ));
            }
            if let Some(undo_loc) = entry.undo {
                if (entry.status & STATUS_HAVE_UNDO) != 0 && !self.undo.location_fits(undo_loc)? {
                    return Err(ChainStateError::CorruptIndex(
                        "best tip undo flatfile location out of bounds",
                    ));
                }
            }
        }

        if let Ok(mut meta_cache) = self.file_meta.lock() {
            meta_cache.blocks = None;
            meta_cache.undo = None;
        }

        Ok(stats)
    }

    fn block_retention(tip_height: i64) -> i64 {
        const BIP159_MIN_BLOCKS_TO_KEEP: i64 = 288;
        max_reorg_depth(tip_height).max(BIP159_MIN_BLOCKS_TO_KEEP)
    }

    fn prune_flatfiles(&self) -> Result<(), ChainStateError> {
        let Some(tip) = self.best_block()? else {
            return Ok(());
        };
        if tip.height < 0 {
            return Ok(());
        }
        let tip_height = i64::from(tip.height);
        let keep_blocks = Self::block_retention(tip_height);
        let prune_height = tip_height - (keep_blocks + 1);
        if prune_height < 0 {
            return Ok(());
        }
        let prune_height =
            i32::try_from(prune_height).map_err(|_| ChainStateError::ValueOutOfRange)?;

        if self.options.prune_blocks {
            self.prune_flatfiles_kind(FlatFileKind::Blocks, prune_height)?;
        }
        if self.options.prune_undo {
            self.prune_flatfiles_kind(FlatFileKind::Undo, prune_height)?;
        }

        Ok(())
    }

    fn prune_flatfiles_kind(
        &self,
        kind: FlatFileKind,
        prune_height: i32,
    ) -> Result<(), ChainStateError> {
        let (pruned_key, last_file_key) = match kind {
            FlatFileKind::Blocks => (
                META_BLOCK_FILES_PRUNED_FILE_KEY,
                META_BLOCK_FILES_LAST_FILE_KEY,
            ),
            FlatFileKind::Undo => (
                META_UNDO_FILES_PRUNED_FILE_KEY,
                META_UNDO_FILES_LAST_FILE_KEY,
            ),
        };
        let Some(last_file_id) = self.meta_u32_le(last_file_key)? else {
            return Ok(());
        };
        let mut next_file_id = self.meta_u32_le(pruned_key)?.unwrap_or(0);

        let mut batch = WriteBatch::new();
        let mut files_to_unlink = Vec::new();
        const MAX_FILES_PER_PRUNE_PASS: usize = 16;
        while next_file_id < last_file_id && files_to_unlink.len() < MAX_FILES_PER_PRUNE_PASS {
            let info_key = match kind {
                FlatFileKind::Blocks => block_file_info_key(next_file_id).to_vec(),
                FlatFileKind::Undo => undo_file_info_key(next_file_id).to_vec(),
            };
            let Some(bytes) = self.store.get(Column::Meta, &info_key)? else {
                break;
            };
            let mut info = FlatFileInfo::decode(&bytes)
                .ok_or(ChainStateError::CorruptIndex("invalid flatfile info entry"))?;
            if info.blocks == 0 {
                break;
            }
            if info.height_last > prune_height {
                break;
            }

            // Clear BlockIndex availability bits before unlinking files on disk.
            if info.height_first >= 0 && info.height_last >= info.height_first {
                for h in info.height_first..=info.height_last {
                    let Some(hash) = self.index.height_hash(h)? else {
                        continue;
                    };
                    let Some(mut entry) = self.block_index_entry(&hash)? else {
                        continue;
                    };
                    match kind {
                        FlatFileKind::Blocks => {
                            if entry.block.file_id == next_file_id
                                && (entry.status & STATUS_HAVE_DATA) != 0
                            {
                                // Legacy lite stores did not retain headers separately. Save
                                // the verified header before removing its last local copy.
                                if self.store.get(Column::BlockHeader, &hash)?.is_none() {
                                    let bytes = self
                                        .block_header_bytes(&hash)?
                                        .ok_or(ChainStateError::MissingHeader)?;
                                    batch.put(Column::BlockHeader, hash, bytes);
                                }
                                entry.status &= !STATUS_HAVE_DATA;
                                batch.put(Column::BlockIndex, hash, entry.encode());
                            }
                        }
                        FlatFileKind::Undo => {
                            if entry.undo.is_some_and(|loc| loc.file_id == next_file_id) {
                                entry.undo = None;
                                entry.status &= !STATUS_HAVE_UNDO;
                                batch.put(Column::BlockIndex, hash, entry.encode());
                                batch.delete(Column::BlockUndo, hash);
                            }
                        }
                    }
                }
            }

            if (info.flags & FLATFILE_INFO_FLAG_PRUNED) == 0 {
                info.flags |= FLATFILE_INFO_FLAG_PRUNED;
                batch.put(Column::Meta, info_key, info.encode());
            }

            files_to_unlink.push(next_file_id);
            next_file_id = next_file_id.saturating_add(1);
        }

        if files_to_unlink.is_empty() {
            return Ok(());
        }

        // Flush and fsync active block/undo flatfiles BEFORE writing and syncing DB metadata so
        // flushing an active IBD write-back overlay can never advance durable DB metadata ahead
        // of on-disk flatfile bytes, and sync DB metadata BEFORE unlinking any pruned flatfiles.
        batch.put(
            Column::Meta,
            pruned_key,
            next_file_id.to_le_bytes().to_vec(),
        );
        self.sync_flatfiles()?;
        self.store.write_batch(&batch)?;
        self.store.sync()?;

        if matches!(kind, FlatFileKind::Blocks) {
            let marker = self.blocks.dir().join(".pruned");
            if let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&marker)
            {
                let _ = file.sync_data();
            }
        }

        if let Ok(mut meta_cache) = self.file_meta.lock() {
            match kind {
                FlatFileKind::Blocks => meta_cache.blocks = None,
                FlatFileKind::Undo => meta_cache.undo = None,
            }
        }

        for file_id in files_to_unlink {
            let remove_result = match kind {
                FlatFileKind::Blocks => self.blocks.remove_file(file_id),
                FlatFileKind::Undo => self.undo.remove_file(file_id),
            };
            match remove_result {
                Ok(()) => {}
                Err(FlatFileError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(ChainStateError::FlatFile(err)),
            }
        }

        Ok(())
    }

    pub fn read_block(&self, location: FileLocation) -> Result<Vec<u8>, ChainStateError> {
        Ok(self.blocks.read(location)?)
    }

    /// Only tolerate a missing body outside the retained window and below the
    /// durably recorded file boundary. A cleared availability flag alone is insufficient.
    pub fn is_pruned_block(
        &self,
        index: &BlockIndexEntry,
        height: i32,
    ) -> Result<bool, ChainStateError> {
        if !self.options.prune_blocks || index.status & STATUS_HAVE_DATA != 0 {
            return Ok(false);
        }
        let Some(tip) = self.best_block()? else {
            return Ok(false);
        };
        let tip = i64::from(tip.height);
        Ok(tip - i64::from(height) > Self::block_retention(tip)
            && self
                .meta_u32_le(META_BLOCK_FILES_PRUNED_FILE_KEY)?
                .is_some_and(|first_kept| index.block.file_id < first_kept))
    }

    pub fn block_location(&self, hash: &[u8; 32]) -> Result<Option<FileLocation>, ChainStateError> {
        Ok(self
            .block_index_entry(hash)?
            .filter(|entry| entry.status & STATUS_HAVE_DATA != 0)
            .map(|entry| entry.block))
    }

    pub fn has_unconnected_blocks(&self) -> bool {
        self.has_unconnected_blocks.load(AtomicOrdering::Acquire)
    }

    pub fn has_unconnected_block(&self, hash: &Hash256) -> Result<bool, ChainStateError> {
        if !self.has_unconnected_blocks.load(AtomicOrdering::Acquire) {
            return Ok(false);
        }
        Ok(self.store.has_prefix(Column::UnconnectedBlock, hash)?)
    }

    pub fn unconnected_block_bytes(
        &self,
        hash: &Hash256,
    ) -> Result<Option<Vec<u8>>, ChainStateError> {
        if !self.has_unconnected_blocks.load(AtomicOrdering::Acquire) {
            return Ok(None);
        }
        Ok(self.store.get(Column::UnconnectedBlock, hash)?)
    }

    pub fn store_unconnected_block_bytes(
        &self,
        batch: &mut WriteBatch,
        hash: &Hash256,
        bytes: &[u8],
    ) {
        batch.put(Column::UnconnectedBlock, *hash, bytes);
    }

    pub fn delete_unconnected_block(&self, batch: &mut WriteBatch, hash: &Hash256) {
        batch.delete(Column::UnconnectedBlock, *hash);
    }

    pub fn block_index_entry(
        &self,
        hash: &Hash256,
    ) -> Result<Option<BlockIndexEntry>, ChainStateError> {
        let bytes = match self.store.get(Column::BlockIndex, hash)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        BlockIndexEntry::decode(&bytes)
            .ok_or(ChainStateError::CorruptIndex("invalid block index entry"))
            .map(Some)
    }

    fn clear_block_index_undo(
        &self,
        hash: &Hash256,
        batch: &mut WriteBatch,
    ) -> Result<(), ChainStateError> {
        let Some(mut entry) = self.block_index_entry(hash)? else {
            return Ok(());
        };
        if entry.undo.is_none() && (entry.status & STATUS_HAVE_UNDO) == 0 {
            return Ok(());
        }
        entry.undo = None;
        entry.status &= !STATUS_HAVE_UNDO;
        batch.put(Column::BlockIndex, hash, entry.encode());
        Ok(())
    }

    fn flatfile_info_cached(
        &self,
        kind: FlatFileKind,
        file_id: u32,
    ) -> Result<FlatFileInfo, ChainStateError> {
        if let Ok(cache) = self.file_meta.lock() {
            let tracked = match kind {
                FlatFileKind::Blocks => cache.blocks,
                FlatFileKind::Undo => cache.undo,
            };
            if let Some(tracked) = tracked {
                if tracked.file_id == file_id {
                    return Ok(tracked.info);
                }
            }
        }

        let key = match kind {
            FlatFileKind::Blocks => block_file_info_key(file_id).to_vec(),
            FlatFileKind::Undo => undo_file_info_key(file_id).to_vec(),
        };
        let info = match self.store.get(Column::Meta, &key)? {
            Some(bytes) => FlatFileInfo::decode(&bytes)
                .ok_or(ChainStateError::CorruptIndex("invalid flatfile info entry"))?,
            None => FlatFileInfo::default(),
        };
        if let Ok(mut cache) = self.file_meta.lock() {
            let tracked = TrackedFlatFile { file_id, info };
            match kind {
                FlatFileKind::Blocks => cache.blocks = Some(tracked),
                FlatFileKind::Undo => cache.undo = Some(tracked),
            }
        }
        Ok(info)
    }

    fn flatfile_high_cached(
        &self,
        kind: FlatFileKind,
        last_file_key: &[u8],
        last_len_key: &[u8],
    ) -> Result<Option<(u32, u64)>, ChainStateError> {
        if let Ok(cache) = self.file_meta.lock() {
            let cached = match kind {
                FlatFileKind::Blocks => cache.blocks_high,
                FlatFileKind::Undo => cache.undo_high,
            };
            if let Some(high) = cached {
                return Ok(high);
            }
        }
        let high = match (
            self.meta_u32_le(last_file_key)?,
            self.meta_u64_le(last_len_key)?,
        ) {
            (Some(prev_file), Some(prev_len)) => Some((prev_file, prev_len)),
            _ => None,
        };
        if let Ok(mut cache) = self.file_meta.lock() {
            match kind {
                FlatFileKind::Blocks => cache.blocks_high = Some(high),
                FlatFileKind::Undo => cache.undo_high = Some(high),
            }
        }
        Ok(high)
    }

    fn update_flatfile_meta(
        &self,
        batch: &mut WriteBatch,
        kind: FlatFileKind,
        file_id: u32,
        file_len: u64,
        height: i32,
        time: u32,
    ) -> Result<(), ChainStateError> {
        let mut info = self.flatfile_info_cached(kind, file_id)?;
        if info.blocks == 0 {
            info.height_first = height;
            info.time_first = time;
            info.height_last = height;
            info.time_last = time;
        } else {
            info.height_first = info.height_first.min(height);
            info.height_last = info.height_last.max(height);
            info.time_first = info.time_first.min(time);
            info.time_last = info.time_last.max(time);
        }
        info.blocks = info
            .blocks
            .checked_add(1)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        info.size = info.size.max(file_len);

        let (info_key, last_file_key, last_len_key) = match kind {
            FlatFileKind::Blocks => (
                block_file_info_key(file_id).to_vec(),
                META_BLOCK_FILES_LAST_FILE_KEY,
                META_BLOCK_FILES_LAST_LEN_KEY,
            ),
            FlatFileKind::Undo => (
                undo_file_info_key(file_id).to_vec(),
                META_UNDO_FILES_LAST_FILE_KEY,
                META_UNDO_FILES_LAST_LEN_KEY,
            ),
        };
        batch.put(Column::Meta, info_key, info.encode());

        let prev_high = self.flatfile_high_cached(kind, last_file_key, last_len_key)?;
        if prev_high.is_none_or(|prev| (file_id, file_len) >= prev) {
            batch.put(Column::Meta, last_file_key, file_id.to_le_bytes().to_vec());
            batch.put(Column::Meta, last_len_key, file_len.to_le_bytes().to_vec());
        }

        Ok(())
    }

    pub fn height_hash(&self, height: i32) -> Result<Option<Hash256>, ChainStateError> {
        Ok(self.index.height_hash(height)?)
    }

    pub fn sprout_witness_paths(
        &self,
        commitments: &[Hash256],
    ) -> Result<
        (
            Vec<Option<[u8; fluxd_shielded::SPROUT_WITNESS_PATH_SIZE]>>,
            Hash256,
        ),
        ChainStateError,
    > {
        use std::collections::HashMap;

        use incrementalmerkletree::witness::IncrementalWitness;

        use crate::shielded::{sprout_root_hash, SproutNode, SproutTree, SPROUT_TREE_DEPTH};

        fn encode_sprout_path(
            path: &incrementalmerkletree::MerklePath<SproutNode, SPROUT_TREE_DEPTH>,
        ) -> [u8; fluxd_shielded::SPROUT_WITNESS_PATH_SIZE] {
            let mut out = [0u8; fluxd_shielded::SPROUT_WITNESS_PATH_SIZE];
            out[0] = SPROUT_TREE_DEPTH;
            let mut cursor = 1usize;
            for node in path.path_elems().iter().rev() {
                out[cursor] = 32;
                cursor += 1;
                out[cursor..cursor + 32].copy_from_slice(&node.to_hash());
                cursor += 32;
            }
            let position = u64::from(path.position());
            out[cursor..cursor + 8].copy_from_slice(&position.to_le_bytes());
            out
        }

        let Some(tip) = self.best_block()? else {
            return Err(ChainStateError::InvalidHeader(
                "missing best block for sprout witness scan",
            ));
        };

        let mut want: HashMap<Hash256, Vec<usize>> = HashMap::new();
        for (i, commitment) in commitments.iter().enumerate() {
            want.entry(*commitment).or_default().push(i);
        }

        let mut tree = SproutTree::empty();
        let mut witnesses: Vec<Option<IncrementalWitness<SproutNode, SPROUT_TREE_DEPTH>>> =
            vec![None; commitments.len()];

        for height in 0..=tip.height {
            let hash = self
                .height_hash(height)?
                .ok_or(ChainStateError::CorruptIndex(
                    "missing height index entry while scanning sprout witness",
                ))?;
            let location = self
                .block_location(&hash)?
                .ok_or(ChainStateError::CorruptIndex(
                    "missing block location while scanning sprout witness",
                ))?;
            let bytes = self.read_block(location)?;
            let block = Block::consensus_decode(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid block bytes"))?;

            for tx in &block.transactions {
                for joinsplit in &tx.join_splits {
                    for commitment in &joinsplit.commitments {
                        let node = SproutNode::from_hash(commitment);
                        tree.append(node).map_err(|_| {
                            ChainStateError::InvalidHeader("sprout commitment tree is full")
                        })?;

                        for witness in witnesses.iter_mut().filter_map(|w| w.as_mut()) {
                            witness.append(node).map_err(|_| {
                                ChainStateError::InvalidHeader("sprout witness append failed")
                            })?;
                        }

                        if let Some(indexes) = want.get(commitment) {
                            let witness = IncrementalWitness::from_tree(tree.clone()).ok_or(
                                ChainStateError::InvalidHeader("sprout witness state missing"),
                            )?;
                            for i in indexes {
                                witnesses[*i] = Some(witness.clone());
                            }
                        }
                    }
                }
            }
        }

        let anchor = sprout_root_hash(&tree);
        let mut out = Vec::with_capacity(witnesses.len());
        for witness in witnesses {
            let encoded = witness
                .and_then(|witness| witness.path())
                .map(|path| encode_sprout_path(&path));
            out.push(encoded);
        }
        Ok((out, anchor))
    }

    pub fn scan_headers(&self) -> Result<Vec<(Hash256, HeaderEntry)>, ChainStateError> {
        Ok(self.index.scan_headers()?)
    }

    pub fn for_each_header<F>(&self, visitor: F) -> Result<(), ChainStateError>
    where
        F: FnMut(Hash256, HeaderEntry) -> Result<(), StoreError>,
    {
        Ok(self.index.for_each_header(visitor)?)
    }

    pub fn block_header_bytes(&self, hash: &[u8; 32]) -> Result<Option<Vec<u8>>, ChainStateError> {
        if let Some(bytes) = self.store.get(Column::BlockHeader, hash)? {
            return Ok(Some(bytes));
        }
        // Legacy lite databases kept only the index and recent full blocks.
        if !self.options.prune_blocks {
            return Ok(None);
        }
        let Some(location) = self.block_location(hash)? else {
            return Ok(None);
        };
        let bytes = self.read_block(location)?;
        let header = fluxd_primitives::block::BlockHeader::consensus_decode_prefix(&bytes)
            .map_err(|_| ChainStateError::CorruptIndex("invalid retained block header"))?;
        if header.hash() != *hash {
            return Err(ChainStateError::CorruptIndex(
                "retained block header hash mismatch",
            ));
        }
        Ok(Some(header.consensus_encode()))
    }

    pub fn block_logical_time(&self, hash: &Hash256) -> Result<Option<u32>, ChainStateError> {
        let bytes = match self.store.get(Column::BlockTimestamp, hash)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        if bytes.len() != 4 {
            return Err(ChainStateError::CorruptIndex(
                "invalid block timestamp entry",
            ));
        }
        let mut buf = [0u8; 4];
        buf.copy_from_slice(&bytes);
        Ok(Some(u32::from_be_bytes(buf)))
    }

    pub fn has_block_undo(&self, hash: &Hash256) -> Result<bool, ChainStateError> {
        let Some(bytes) = self.store.get(Column::BlockUndo, hash)? else {
            return Ok(false);
        };
        if bytes.len() == 16 {
            let Some(location) = FileLocation::decode(&bytes) else {
                return Ok(false);
            };
            return Ok(self.undo.location_fits(location)?);
        }
        Ok(!bytes.is_empty())
    }

    pub fn read_block_undo(
        &self,
        hash: &Hash256,
        prev_block_hash: &Hash256,
    ) -> Result<Option<BlockUndo>, ChainStateError> {
        self.block_undo(hash, prev_block_hash)
    }

    fn block_undo(
        &self,
        hash: &Hash256,
        prev_block_hash: &Hash256,
    ) -> Result<Option<BlockUndo>, ChainStateError> {
        let bytes = match self.store.get(Column::BlockUndo, hash)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        if bytes.len() == 16 {
            let location = FileLocation::decode(&bytes)
                .ok_or(ChainStateError::CorruptIndex("invalid block undo entry"))?;
            let undo_bytes = self.undo.read(location)?;
            return BlockUndo::decode_with_checksum(&undo_bytes, prev_block_hash)
                .map(Some)
                .map_err(|_| {
                    ChainStateError::CorruptIndex("corrupt or mismatched block undo entry")
                });
        }
        BlockUndo::decode_with_checksum(&bytes, prev_block_hash)
            .map(Some)
            .map_err(|_| ChainStateError::CorruptIndex("corrupt or mismatched block undo entry"))
    }

    fn prune_block_undo(&self, height: i32, batch: &mut WriteBatch) -> Result<(), ChainStateError> {
        if height < 0 {
            return Ok(());
        }
        let max_depth = max_reorg_depth(height as i64) as i32;
        let prune_height = height.saturating_sub(max_depth.saturating_add(1));
        if prune_height < 0 {
            return Ok(());
        }
        if let Some(hash) = self.index.height_hash(prune_height)? {
            batch.delete(Column::BlockUndo, hash);
            self.clear_block_index_undo(&hash, batch)?;
        }
        Ok(())
    }

    pub fn scan_timestamp_index(&self) -> Result<Vec<(u32, Hash256)>, ChainStateError> {
        let entries = self.store.scan_prefix(Column::TimestampIndex, &[])?;
        let mut out = Vec::with_capacity(entries.len());
        for (key, _) in entries {
            if key.len() != 36 {
                continue;
            }
            let mut ts_buf = [0u8; 4];
            ts_buf.copy_from_slice(&key[0..4]);
            let timestamp = u32::from_be_bytes(ts_buf);
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&key[4..36]);
            out.push((timestamp, hash));
        }
        Ok(out)
    }

    pub fn tx_location(&self, txid: &[u8; 32]) -> Result<Option<TxLocation>, ChainStateError> {
        self.tx_index.get(txid).map_err(ChainStateError::from)
    }

    /// Reads the stored BIP 157/158 basic filter header record `(filter_hash, filter_header)`
    /// for `block_hash` without loading the filter body.
    pub fn block_filter_header(
        &self,
        block_hash: &Hash256,
    ) -> Result<Option<(Hash256, Hash256)>, ChainStateError> {
        let Some(bytes) = self.store.get(Column::BlockFilterHeader, block_hash)? else {
            return Ok(None);
        };
        let decoded = crate::gcs_filter::decode_filter_header_record(&bytes).ok_or(
            ChainStateError::CorruptIndex("invalid block filter header entry"),
        )?;
        Ok(Some(decoded))
    }

    /// Reads the stored BIP 157/158 basic compact block filter and header chain tuple
    /// `(filter_bytes, filter_hash, filter_header)` for `block_hash`.
    pub fn block_filter(
        &self,
        block_hash: &Hash256,
    ) -> Result<Option<(Vec<u8>, Hash256, Hash256)>, ChainStateError> {
        let Some((filter_hash, filter_header)) = self.block_filter_header(block_hash)? else {
            return Ok(None);
        };
        let Some(filter_bytes) = self.store.get(Column::BlockFilter, block_hash)? else {
            return Ok(None);
        };
        Ok(Some((filter_bytes, filter_hash, filter_header)))
    }

    /// Rebuilds the BIP 157/158 basic compact block filter index (`Column::BlockFilter` and
    /// `Column::BlockFilterHeader`) for the active chain from height `0` through `best_block`.
    ///
    /// Resolves spent prevout `scriptPubKey`s from `BlockUndo` when available, from `TxIndex`
    /// when complete, or by tracking live unspent output scripts across the sequential flatfile
    /// scan so standard full nodes without `txindex` or historical undo can rebuild offline.
    pub fn rebuild_block_filter_index<F>(&self, mut on_progress: F) -> Result<u64, ChainStateError>
    where
        F: FnMut(i32, i32),
    {
        const COMMIT_BATCH_BLOCKS: usize = 500;
        const TX_SCRIPT_CACHE_CAP: usize = 50_000;
        const BLOCK_READ_CACHE_CAP: usize = 64;

        let Some(best) = self.index.best_block()? else {
            return Ok(0);
        };
        if best.height < 0 {
            return Ok(0);
        }

        // Probe whether txindex covers the active chain (genesis + mid + tip) before using the
        // bounded-memory txindex resolution path; otherwise replay live unspent scripts from
        // genesis so nodes with `txindex=0` and pruned undo can still rebuild cleanly.
        let txindex_has_height = |h: i32| -> Result<bool, ChainStateError> {
            let Some(hash) = self.index.height_hash(h)? else {
                return Ok(false);
            };
            let Some(loc) = self.block_location(&hash)? else {
                return Ok(false);
            };
            let bytes = self.read_block(loc)?;
            let block = Block::consensus_decode(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid block bytes"))?;
            let Some(cb) = block.transactions.first() else {
                return Ok(false);
            };
            let txid = cb.txid()?;
            Ok(self.tx_index.get(&txid)?.is_some())
        };
        let has_complete_txindex = self.options.index_tx
            && txindex_has_height(0)?
            && txindex_has_height(best.height / 2)?
            && txindex_has_height(best.height)?;

        let mut live_scripts: HashMap<OutPointKey, Box<[u8]>, FastKeyBuildHasher> =
            HashMap::with_hasher(FastKeyBuildHasher::default());
        let mut tx_script_cache: HashMap<Hash256, Vec<Box<[u8]>>, FastKeyBuildHasher> =
            HashMap::with_hasher(FastKeyBuildHasher::default());
        let mut tx_script_order: VecDeque<Hash256> = VecDeque::new();
        let mut block_cache: HashMap<(u32, u64), Block> = HashMap::new();
        let mut block_cache_order: VecDeque<(u32, u64)> = VecDeque::new();

        let mut prev_filter_header = [0u8; 32];
        let mut batch = WriteBatch::new();
        batch.reserve(COMMIT_BATCH_BLOCKS * 2);
        let mut pending_blocks = 0usize;
        let mut rebuilt = 0u64;

        for height in 0..=best.height {
            let hash = self
                .index
                .height_hash(height)?
                .ok_or(ChainStateError::CorruptIndex("missing height index entry"))?;
            let location = self
                .block_location(&hash)?
                .ok_or(ChainStateError::CorruptIndex("missing block index entry"))?;
            let bytes = self.read_block(location)?;
            let block = Block::consensus_decode(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid block bytes"))?;

            let mut spent_scripts: Vec<Vec<u8>> = Vec::new();
            if has_complete_txindex {
                if let Some(undo) = self.read_block_undo(&hash, &block.header.prev_block)? {
                    spent_scripts.reserve(undo.spent.len());
                    for spent in undo.spent {
                        if !spent.entry.script_pubkey.is_empty() {
                            spent_scripts.push(spent.entry.script_pubkey);
                        }
                    }
                    for tx in &block.transactions {
                        let txid = tx.txid()?;
                        let scripts: Vec<Box<[u8]>> = tx
                            .vout
                            .iter()
                            .map(|o| o.script_pubkey.clone().into_boxed_slice())
                            .collect();
                        if tx_script_cache.insert(txid, scripts).is_none() {
                            tx_script_order.push_back(txid);
                            while tx_script_cache.len() > TX_SCRIPT_CACHE_CAP {
                                if let Some(evicted) = tx_script_order.pop_front() {
                                    tx_script_cache.remove(&evicted);
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                } else {
                    let mut block_created: HashMap<Hash256, Vec<Box<[u8]>>, FastKeyBuildHasher> =
                        HashMap::with_hasher(FastKeyBuildHasher::default());
                    for (tx_index, tx) in block.transactions.iter().enumerate() {
                        let txid = tx.txid()?;
                        if tx_index != 0 {
                            for input in &tx.vin {
                                let script_opt: Option<&[u8]> = block_created
                                    .get(&input.prevout.hash)
                                    .and_then(|outs| outs.get(input.prevout.index as usize))
                                    .map(Box::as_ref)
                                    .or_else(|| {
                                        tx_script_cache
                                            .get(&input.prevout.hash)
                                            .and_then(|outs| outs.get(input.prevout.index as usize))
                                            .map(Box::as_ref)
                                    });
                                if let Some(script) = script_opt {
                                    if !script.is_empty() {
                                        spent_scripts.push(script.to_vec());
                                    }
                                    continue;
                                }
                                let tx_loc =
                                    self.tx_index
                                        .get(&input.prevout.hash)?
                                        .ok_or(ChainStateError::CorruptIndex(
                                        "missing txindex entry while rebuilding block filter index",
                                    ))?;
                                let cache_key = (tx_loc.block.file_id, tx_loc.block.offset);
                                if let std::collections::hash_map::Entry::Vacant(e) =
                                    block_cache.entry(cache_key)
                                {
                                    let prev_bytes = self.read_block(tx_loc.block)?;
                                    let prev_block =
                                        Block::consensus_decode(&prev_bytes).map_err(|_| {
                                            ChainStateError::CorruptIndex(
                                                "invalid prevout block bytes",
                                            )
                                        })?;
                                    e.insert(prev_block);
                                    block_cache_order.push_back(cache_key);
                                    while block_cache.len() > BLOCK_READ_CACHE_CAP {
                                        if let Some(evicted) = block_cache_order.pop_front() {
                                            block_cache.remove(&evicted);
                                        } else {
                                            break;
                                        }
                                    }
                                }
                                let prev_block = block_cache.get(&cache_key).ok_or(
                                    ChainStateError::CorruptIndex("missing cached prevout block"),
                                )?;
                                let prev_tx = prev_block
                                    .transactions
                                    .get(tx_loc.index as usize)
                                    .ok_or(ChainStateError::CorruptIndex(
                                        "txindex tx offset out of bounds",
                                    ))?;
                                let prev_out = prev_tx
                                    .vout
                                    .get(input.prevout.index as usize)
                                    .ok_or(ChainStateError::CorruptIndex(
                                        "txindex vout offset out of bounds",
                                    ))?;
                                if !prev_out.script_pubkey.is_empty() {
                                    spent_scripts.push(prev_out.script_pubkey.clone());
                                }
                                let prev_scripts: Vec<Box<[u8]>> = prev_tx
                                    .vout
                                    .iter()
                                    .map(|o| o.script_pubkey.clone().into_boxed_slice())
                                    .collect();
                                if tx_script_cache
                                    .insert(input.prevout.hash, prev_scripts)
                                    .is_none()
                                {
                                    tx_script_order.push_back(input.prevout.hash);
                                    while tx_script_cache.len() > TX_SCRIPT_CACHE_CAP {
                                        if let Some(evicted) = tx_script_order.pop_front() {
                                            tx_script_cache.remove(&evicted);
                                        } else {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        let scripts: Vec<Box<[u8]>> = tx
                            .vout
                            .iter()
                            .map(|o| o.script_pubkey.clone().into_boxed_slice())
                            .collect();
                        block_created.insert(txid, scripts.clone());
                        if tx_script_cache.insert(txid, scripts).is_none() {
                            tx_script_order.push_back(txid);
                            while tx_script_cache.len() > TX_SCRIPT_CACHE_CAP {
                                if let Some(evicted) = tx_script_order.pop_front() {
                                    tx_script_cache.remove(&evicted);
                                } else {
                                    break;
                                }
                            }
                        }
                    }
                }
            } else {
                for (tx_index, tx) in block.transactions.iter().enumerate() {
                    let txid = tx.txid()?;
                    if tx_index != 0 {
                        for input in &tx.vin {
                            let key = outpoint_key_bytes(&input.prevout);
                            let script = live_scripts
                                .remove(&key)
                                .ok_or(ChainStateError::MissingInput)?;
                            if !script.is_empty() {
                                spent_scripts.push(script.into_vec());
                            }
                        }
                    }
                    for (out_index, output) in tx.vout.iter().enumerate() {
                        if is_unspendable(&output.script_pubkey) {
                            continue;
                        }
                        let outpoint = OutPoint {
                            hash: txid,
                            index: out_index as u32,
                        };
                        live_scripts.insert(
                            outpoint_key_bytes(&outpoint),
                            output.script_pubkey.clone().into_boxed_slice(),
                        );
                    }
                }
            }

            let filter =
                crate::gcs_filter::BasicBlockFilter::from_block(&hash, &block, &spent_scripts);
            let filter_hash = filter.filter_hash();
            let filter_header =
                crate::gcs_filter::compute_filter_header(&filter_hash, &prev_filter_header);
            let header_record =
                crate::gcs_filter::encode_filter_header_record(&filter_hash, &filter_header);

            batch.put(Column::BlockFilter, hash, filter.content);
            batch.put(Column::BlockFilterHeader, hash, header_record);
            prev_filter_header = filter_header;
            pending_blocks += 1;
            rebuilt = rebuilt.saturating_add(1);

            if pending_blocks >= COMMIT_BATCH_BLOCKS {
                let commit = std::mem::replace(&mut batch, WriteBatch::new());
                batch.reserve(COMMIT_BATCH_BLOCKS * 2);
                self.commit_batch(commit)?;
                pending_blocks = 0;
            }
            on_progress(height, best.height);
        }

        if !batch.is_empty() {
            self.commit_batch(batch)?;
        }

        Ok(rebuilt)
    }

    pub fn spent_info(
        &self,
        outpoint: &OutPoint,
    ) -> Result<Option<SpentIndexValue>, ChainStateError> {
        self.spent_index
            .get(outpoint)
            .map_err(ChainStateError::from)
    }

    pub fn address_outpoints(
        &self,
        script_pubkey: &[u8],
    ) -> Result<Vec<OutPoint>, ChainStateError> {
        Ok(self.address_index.scan(script_pubkey)?)
    }

    pub fn address_outpoints_by_script_hash(
        &self,
        script_hash: &Hash256,
    ) -> Result<Vec<OutPoint>, ChainStateError> {
        Ok(self.address_index.scan_by_script_hash(script_hash)?)
    }

    pub fn for_each_address_outpoint_by_script_hash(
        &self,
        script_hash: &Hash256,
        visitor: &mut dyn FnMut(OutPoint) -> Result<(), StoreError>,
    ) -> Result<(), ChainStateError> {
        self.address_index
            .for_each_by_script_hash(script_hash, visitor)?;
        Ok(())
    }

    /// Scans the live UTXO set (`Column::Utxo`) for all unspent outputs matching any
    /// `script_pubkey` in `scripts` without requiring `addressindex` to be enabled.
    pub fn scan_utxos_for_scripts(
        &self,
        scripts: &[Vec<u8>],
    ) -> Result<Vec<(OutPoint, UtxoEntry)>, ChainStateError> {
        if scripts.is_empty() {
            return Ok(Vec::new());
        }
        let needles: HashSet<&[u8]> = scripts.iter().map(Vec::as_slice).collect();
        let mut matches = Vec::new();
        let mut visitor = |key: &[u8], value: &[u8]| -> Result<(), StoreError> {
            let Some(script) = UtxoEntry::encoded_script_pubkey(value) else {
                return Ok(());
            };
            if !needles.contains(script) {
                return Ok(());
            }
            let Some(outpoint_key) = OutPointKey::from_slice(key) else {
                return Ok(());
            };
            let entry =
                UtxoEntry::decode(value).map_err(|err| StoreError::Backend(err.to_string()))?;
            matches.push((outpoint_key.to_outpoint(), entry));
            Ok(())
        };
        self.store
            .for_each_prefix(Column::Utxo, &[], &mut visitor)?;
        Ok(matches)
    }

    pub fn address_deltas(
        &self,
        script_pubkey: &[u8],
    ) -> Result<Vec<crate::address_deltas::AddressDeltaEntry>, ChainStateError> {
        Ok(self.address_deltas.scan(script_pubkey)?)
    }

    pub fn address_deltas_by_script_hash(
        &self,
        script_hash: &Hash256,
    ) -> Result<Vec<crate::address_deltas::AddressDeltaEntry>, ChainStateError> {
        Ok(self.address_deltas.scan_by_script_hash(script_hash)?)
    }

    pub fn address_delta_value_for_script_hash(
        &self,
        script_hash: &Hash256,
        height: u32,
        tx_index: u32,
        txid: &Hash256,
        index: u32,
        spending: bool,
    ) -> Result<Option<i64>, ChainStateError> {
        let key = crate::address_deltas::address_delta_key(
            script_hash,
            height,
            tx_index,
            txid,
            index,
            spending,
        );
        let bytes = match self.store.get(Column::AddressDelta, &key)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        if bytes.len() != 8 {
            return Err(ChainStateError::CorruptIndex("invalid address delta entry"));
        }
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&bytes);
        Ok(Some(i64::from_le_bytes(buf)))
    }

    pub fn address_outpoint_present_for_script_hash(
        &self,
        script_hash: &Hash256,
        outpoint: &OutPoint,
    ) -> Result<bool, ChainStateError> {
        let key =
            crate::address_index::address_outpoint_key_with_script_hash(script_hash, outpoint);
        Ok(self.store.get(Column::AddressOutpoint, &key)?.is_some())
    }

    pub fn for_each_address_delta(
        &self,
        script_pubkey: &[u8],
        visitor: &mut dyn FnMut(crate::address_deltas::AddressDeltaEntry) -> Result<(), StoreError>,
    ) -> Result<(), ChainStateError> {
        self.address_deltas.for_each(script_pubkey, visitor)?;
        Ok(())
    }

    pub fn for_each_address_delta_by_script_hash(
        &self,
        script_hash: &Hash256,
        visitor: &mut dyn FnMut(crate::address_deltas::AddressDeltaEntry) -> Result<(), StoreError>,
    ) -> Result<(), ChainStateError> {
        self.address_deltas
            .for_each_by_script_hash(script_hash, visitor)?;
        Ok(())
    }

    pub fn utxo_exists(&self, outpoint: &OutPoint) -> Result<bool, ChainStateError> {
        let key = outpoint_key_bytes(outpoint);
        Ok(self.store.get(Column::Utxo, key.as_bytes())?.is_some())
    }

    pub fn utxo_entry(&self, outpoint: &OutPoint) -> Result<Option<UtxoEntry>, ChainStateError> {
        let key = outpoint_key_bytes(outpoint);
        self.utxo_entry_cached(key)
    }

    fn utxo_entry_cached(&self, key: OutPointKey) -> Result<Option<UtxoEntry>, ChainStateError> {
        self.utxo_entry_cached_inner(key, None)
    }

    /// Looks up a UTXO that is being spent without polluting `utxo_cache` on a DB miss
    /// (since the coin is about to be deleted when the block commits).
    fn utxo_entry_for_spend(
        &self,
        key: OutPointKey,
        cache_stats: &mut UtxoCacheStats,
    ) -> Result<Option<UtxoEntry>, ChainStateError> {
        if let Ok(mut cache) = self.utxo_cache.lock() {
            if let Some(bytes) = cache.get(&key) {
                cache_stats.hits = cache_stats.hits.saturating_add(1);
                let entry =
                    UtxoEntry::decode(bytes).map_err(|err| StoreError::Backend(err.to_string()))?;
                return Ok(Some(entry));
            }
        }
        cache_stats.misses = cache_stats.misses.saturating_add(1);
        let bytes = match self.store.get(Column::Utxo, key.as_bytes())? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let entry =
            UtxoEntry::decode(&bytes).map_err(|err| StoreError::Backend(err.to_string()))?;
        Ok(Some(entry))
    }

    fn utxo_entry_cached_inner(
        &self,
        key: OutPointKey,
        cache_stats: Option<&mut UtxoCacheStats>,
    ) -> Result<Option<UtxoEntry>, ChainStateError> {
        if let Ok(mut cache) = self.utxo_cache.lock() {
            if let Some(bytes) = cache.get(&key) {
                if let Some(stats) = cache_stats {
                    stats.hits = stats.hits.saturating_add(1);
                }
                let entry =
                    UtxoEntry::decode(bytes).map_err(|err| StoreError::Backend(err.to_string()))?;
                return Ok(Some(entry));
            }
        }

        if let Some(stats) = cache_stats {
            stats.misses = stats.misses.saturating_add(1);
        }

        let bytes = match self.store.get(Column::Utxo, key.as_bytes())? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let entry =
            UtxoEntry::decode(&bytes).map_err(|err| StoreError::Backend(err.to_string()))?;
        if let Ok(mut cache) = self.utxo_cache.lock() {
            cache.insert(key, bytes.into_boxed_slice());
        }
        Ok(Some(entry))
    }

    pub fn utxo_stats(&self) -> Result<Option<UtxoStats>, ChainStateError> {
        if let Ok(cache) = self.utxo_stats_cache.lock() {
            if let Some(cached) = *cache {
                return Ok(cached);
            }
        }
        let result = match self.store.get(Column::Meta, UTXO_STATS_KEY)? {
            Some(bytes) => Some(
                UtxoStats::decode(&bytes)
                    .map_err(|_| ChainStateError::CorruptIndex("invalid utxo stats"))?,
            ),
            None => None,
        };
        if let Ok(mut cache) = self.utxo_stats_cache.lock() {
            *cache = Some(result);
        }
        Ok(result)
    }

    pub fn ensure_utxo_stats(&self) -> Result<UtxoStats, ChainStateError> {
        if let Some(stats) = self.utxo_stats()? {
            return Ok(stats);
        }
        let stats = self.compute_utxo_stats()?;
        let mut batch = WriteBatch::new();
        batch.put(Column::Meta, UTXO_STATS_KEY, stats.encode());
        self.commit_batch(batch)?;
        Ok(stats)
    }

    pub fn utxo_stats_or_compute(&self) -> Result<UtxoStats, ChainStateError> {
        if let Some(stats) = self.utxo_stats()? {
            return Ok(stats);
        }
        self.compute_utxo_stats()
    }

    pub fn utxo_set_info(&self) -> Result<UtxoSetInfo, ChainStateError> {
        let best_hash = self.best_block()?.map(|tip| tip.hash).unwrap_or([0u8; 32]);
        let mut hasher = Sha256::new();
        hasher.update(best_hash);

        #[derive(Clone)]
        struct UtxoOutput {
            vout: u32,
            value: i64,
            script_pubkey: Vec<u8>,
        }

        fn finalize_tx_group(
            hasher: &mut Sha256,
            outputs: &mut Vec<UtxoOutput>,
            info: &mut UtxoSetInfo,
        ) -> Result<(), StoreError> {
            if outputs.is_empty() {
                return Ok(());
            }

            outputs.sort_by_key(|output| output.vout);

            info.transactions = info
                .transactions
                .checked_add(1)
                .ok_or_else(|| StoreError::Backend("utxo transactions overflow".to_string()))?;
            info.bytes_serialized = info
                .bytes_serialized
                .checked_add(32)
                .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;

            for output in outputs.iter() {
                let index = output.vout as u64 + 1;
                let index_bytes = update_hash_with_varint(hasher, index);
                info.bytes_serialized = info
                    .bytes_serialized
                    .checked_add(index_bytes)
                    .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;

                hasher.update(output.value.to_le_bytes());
                let script_len = output.script_pubkey.len() as u64;
                let script_len_bytes = update_hash_with_compact_size(hasher, script_len);
                hasher.update(&output.script_pubkey);

                info.bytes_serialized = info
                    .bytes_serialized
                    .checked_add(8)
                    .and_then(|bytes| bytes.checked_add(script_len_bytes))
                    .and_then(|bytes| bytes.checked_add(script_len))
                    .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;
            }

            let end_bytes = update_hash_with_varint(hasher, 0);
            info.bytes_serialized = info
                .bytes_serialized
                .checked_add(end_bytes)
                .ok_or_else(|| StoreError::Backend("utxo bytes overflow".to_string()))?;

            outputs.clear();
            Ok(())
        }

        let mut info = UtxoSetInfo::default();
        let mut current_txid: Option<[u8; 32]> = None;
        let mut current_outputs: Vec<UtxoOutput> = Vec::new();

        let mut visitor = |key: &[u8], value: &[u8]| -> Result<(), StoreError> {
            if key.len() != crate::utxo::OUTPOINT_KEY_LEN {
                return Err(StoreError::Backend("invalid utxo key length".to_string()));
            }
            let mut txid = [0u8; 32];
            txid.copy_from_slice(&key[..32]);
            if current_txid.map(|current| current != txid).unwrap_or(true) {
                finalize_tx_group(&mut hasher, &mut current_outputs, &mut info)?;
                current_txid = Some(txid);
            }

            let vout = u32::from_le_bytes([key[32], key[33], key[34], key[35]]);
            let entry =
                UtxoEntry::decode(value).map_err(|err| StoreError::Backend(err.to_string()))?;
            info.txouts = info
                .txouts
                .checked_add(1)
                .ok_or_else(|| StoreError::Backend("utxo txouts overflow".to_string()))?;
            info.total_amount = info
                .total_amount
                .checked_add(entry.value)
                .ok_or_else(|| StoreError::Backend("utxo total overflow".to_string()))?;

            current_outputs.push(UtxoOutput {
                vout,
                value: entry.value,
                script_pubkey: entry.script_pubkey,
            });
            Ok(())
        };

        self.store
            .for_each_prefix(Column::Utxo, &[], &mut visitor)?;
        finalize_tx_group(&mut hasher, &mut current_outputs, &mut info)
            .map_err(ChainStateError::Store)?;

        let first = hasher.finalize();
        let second = Sha256::digest(first);
        info.hash_serialized.copy_from_slice(&second);

        Ok(info)
    }

    pub fn value_pools(&self) -> Result<Option<ValuePools>, ChainStateError> {
        if let Ok(cache) = self.value_pools_cache.lock() {
            if let Some(cached) = *cache {
                return Ok(cached);
            }
        }
        let result = match self.store.get(Column::Meta, VALUE_POOLS_KEY)? {
            Some(bytes) => Some(
                ValuePools::decode(&bytes)
                    .map_err(|_| ChainStateError::CorruptIndex("invalid value pools"))?,
            ),
            None => None,
        };
        if let Ok(mut cache) = self.value_pools_cache.lock() {
            *cache = Some(result);
        }
        Ok(result)
    }

    pub fn ensure_value_pools(&self) -> Result<ValuePools, ChainStateError> {
        if let Some(pools) = self.value_pools()? {
            return Ok(pools);
        }
        let pools = self.compute_value_pools()?;
        let mut batch = WriteBatch::new();
        batch.put(Column::Meta, VALUE_POOLS_KEY, pools.encode());
        self.commit_batch(batch)?;
        Ok(pools)
    }

    pub fn value_pools_or_compute(&self) -> Result<ValuePools, ChainStateError> {
        if let Some(pools) = self.value_pools()? {
            return Ok(pools);
        }
        self.compute_value_pools()
    }

    fn compute_utxo_stats(&self) -> Result<UtxoStats, ChainStateError> {
        let mut txouts = 0u64;
        let mut total_amount = 0i64;
        let mut visitor = |_: &[u8], value: &[u8]| -> Result<(), StoreError> {
            let entry =
                UtxoEntry::decode(value).map_err(|err| StoreError::Backend(err.to_string()))?;
            txouts = txouts
                .checked_add(1)
                .ok_or_else(|| StoreError::Backend("utxo txouts overflow".to_string()))?;
            total_amount = total_amount
                .checked_add(entry.value)
                .ok_or_else(|| StoreError::Backend("utxo total overflow".to_string()))?;
            Ok(())
        };
        self.store
            .for_each_prefix(Column::Utxo, &[], &mut visitor)?;
        Ok(UtxoStats {
            txouts,
            total_amount,
        })
    }

    fn compute_value_pools(&self) -> Result<ValuePools, ChainStateError> {
        let best = match self.best_block()? {
            Some(tip) => tip,
            None => return Ok(ValuePools::default()),
        };
        if best.height < 0 {
            return Ok(ValuePools::default());
        }

        let mut pools = ValuePools::default();
        let mut last_progress = Instant::now();
        for height in 0..=best.height {
            let hash = self
                .height_hash(height)?
                .ok_or(ChainStateError::CorruptIndex("missing height index entry"))?;
            let location = self
                .block_location(&hash)?
                .ok_or(ChainStateError::CorruptIndex("missing block index entry"))?;
            let bytes = self.read_block(location)?;
            let block = Block::consensus_decode(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid block bytes"))?;
            let (sprout_delta, sapling_delta) = value_pool_deltas(&block)?;
            pools.sprout = pools
                .sprout
                .checked_add(sprout_delta)
                .ok_or(ChainStateError::ValueOutOfRange)?;
            pools.sapling = pools
                .sapling
                .checked_add(sapling_delta)
                .ok_or(ChainStateError::ValueOutOfRange)?;
            if pools.sprout < 0 || pools.sapling < 0 {
                return Err(ChainStateError::CorruptIndex(
                    "negative shielded value pool",
                ));
            }
            if height > 0 && height % 100_000 == 0 {
                fluxd_log::log_info!(
                    "Rebuilt value pools to height {} (elapsed {:?})",
                    height,
                    last_progress.elapsed()
                );
                last_progress = Instant::now();
            }
        }
        Ok(pools)
    }

    pub fn fluxnode_records(&self) -> Result<Vec<FluxnodeRecord>, ChainStateError> {
        let entries = self.store.scan_prefix(Column::Fluxnode, &[])?;
        let mut records = Vec::with_capacity(entries.len());
        for (_, value) in entries {
            let record = FluxnodeRecord::decode(&value)
                .map_err(|_| ChainStateError::CorruptIndex("invalid fluxnode record"))?;
            records.push(record);
        }
        Ok(records)
    }

    pub fn fluxnode_key(&self, key: KeyId) -> Result<Option<Vec<u8>>, ChainStateError> {
        Ok(self
            .fluxnode_key_bytes(key)?
            .map(|bytes| bytes.as_ref().to_vec()))
    }

    pub fn fluxnode_key_bytes(&self, key: KeyId) -> Result<Option<Arc<[u8]>>, ChainStateError> {
        if let Ok(mut cache) = self.fluxnode_key_cache.lock() {
            if let Some(bytes) = cache.get(&key.0) {
                return Ok(Some(bytes));
            }
        }
        let bytes = match self.store.get(Column::FluxnodeKey, &key.0)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let bytes = Arc::from(bytes.into_boxed_slice());
        if let Ok(mut cache) = self.fluxnode_key_cache.lock() {
            cache.insert(key.0, Arc::clone(&bytes));
        }
        Ok(Some(bytes))
    }

    fn operator_pubkey_bytes(
        &self,
        collateral: &OutPoint,
    ) -> Result<Option<Arc<[u8]>>, ChainStateError> {
        let key = outpoint_key_bytes(collateral);
        if let Ok(cache) = self.fluxnode_payments.lock() {
            if cache.initialized {
                if let Some(meta) = cache.meta_by_outpoint.get(&key).copied() {
                    return self.fluxnode_key_bytes(meta.operator_pubkey);
                }
            }
        }
        let Some(record) = self.fluxnode_record(collateral)? else {
            return Ok(None);
        };
        self.fluxnode_key_bytes(record.operator_pubkey)
    }

    pub fn fluxnode_delegates(
        &self,
        collateral: &OutPoint,
    ) -> Result<Option<FluxnodeDelegates>, ChainStateError> {
        let key = outpoint_key_bytes(collateral);
        let raw_bytes: Option<Vec<u8>> =
            if let Some(bytes) = self.store.get(Column::FluxnodeDelegates, key.as_bytes())? {
                Some(bytes)
            } else if let Some(record) = self.fluxnode_record(collateral)? {
                match record.delegates {
                    Some(del_key) => Some(
                        self.fluxnode_key_bytes(del_key)?
                            .ok_or(ChainStateError::CorruptIndex(
                                "fluxnode delegates key missing",
                            ))?
                            .to_vec(),
                    ),
                    None => None,
                }
            } else {
                None
            };
        let Some(bytes) = raw_bytes else {
            return Ok(None);
        };
        let mut decoder = Decoder::new(&bytes);
        let delegates = FluxnodeDelegates::consensus_decode(&mut decoder)
            .map_err(|_| ChainStateError::CorruptIndex("invalid fluxnode delegates entry"))?;
        if !decoder.is_empty() || delegates.kind != FluxnodeDelegates::UPDATE {
            return Err(ChainStateError::CorruptIndex(
                "invalid fluxnode delegates entry",
            ));
        }
        Ok(Some(delegates))
    }

    pub fn all_fluxnode_delegates(
        &self,
    ) -> Result<Vec<(OutPoint, FluxnodeDelegates)>, ChainStateError> {
        let mut results = Vec::new();
        self.store
            .for_each_prefix(Column::FluxnodeDelegates, &[], &mut |key, value| {
                let mut key_dec = Decoder::new(key);
                let outpoint = OutPoint::consensus_decode(&mut key_dec)
                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                let mut val_dec = Decoder::new(value);
                let delegates = FluxnodeDelegates::consensus_decode(&mut val_dec)
                    .map_err(|err| StoreError::Backend(err.to_string()))?;
                results.push((outpoint, delegates));
                Ok(())
            })?;
        Ok(results)
    }

    fn delegate_pubkeys_for_outpoint(
        &self,
        collateral: &OutPoint,
    ) -> Result<Vec<Arc<[u8]>>, ChainStateError> {
        let Some(delegates) = self.fluxnode_delegates(collateral)? else {
            return Ok(Vec::new());
        };
        Ok(delegates
            .delegate_starting_keys
            .into_iter()
            .map(|key| Arc::from(key.into_boxed_slice()))
            .collect())
    }

    pub fn validate_fluxnode_tx_for_mempool(
        &self,
        tx: &Transaction,
        txid: &Hash256,
        height: i32,
        params: &ChainParams,
    ) -> Result<(), ChainStateError> {
        let created_utxos = HashMap::new();
        let spent_outpoints = HashSet::new();
        let operator_pubkeys = HashMap::new();
        let mut start_meta = HashMap::new();
        self.validate_fluxnode_tx(
            tx,
            txid,
            height,
            params,
            &created_utxos,
            &spent_outpoints,
            &operator_pubkeys,
            None,
            &mut start_meta,
        )
    }

    fn sprout_anchor_tree(
        &self,
        anchor: &fluxd_consensus::Hash256,
    ) -> Result<Option<SproutTree>, ChainStateError> {
        if *anchor == sprout_empty_root_hash() {
            return Ok(Some(empty_sprout_tree()));
        }
        let bytes = match self.anchors_sprout.get(anchor)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        };
        let tree = sprout_tree_from_bytes(&bytes)
            .map_err(|_| ChainStateError::CorruptIndex("invalid sprout anchor tree"))?;
        Ok(Some(tree))
    }

    pub fn sprout_anchor_exists(
        &self,
        anchor: &fluxd_consensus::Hash256,
    ) -> Result<bool, ChainStateError> {
        if *anchor == sprout_empty_root_hash() {
            return Ok(true);
        }
        Ok(self.anchors_sprout.contains(anchor)?)
    }

    pub fn sapling_anchor_exists(
        &self,
        anchor: &fluxd_consensus::Hash256,
    ) -> Result<bool, ChainStateError> {
        if *anchor == sapling_empty_root_hash() {
            return Ok(true);
        }
        Ok(self.anchors_sapling.contains(anchor)?)
    }

    pub fn sprout_nullifier_spent(
        &self,
        nullifier: &fluxd_consensus::Hash256,
    ) -> Result<bool, ChainStateError> {
        Ok(self.nullifiers_sprout.contains(nullifier)?)
    }

    pub fn sapling_nullifier_spent(
        &self,
        nullifier: &fluxd_consensus::Hash256,
    ) -> Result<bool, ChainStateError> {
        Ok(self.nullifiers_sapling.contains(nullifier)?)
    }
}

const SPROUT_TREE_KEY: &[u8] = b"sprout_tree";
const SAPLING_TREE_KEY: &[u8] = b"sapling_tree";
const UTXO_STATS_KEY: &[u8] = b"utxo_stats_v1";
const VALUE_POOLS_KEY: &[u8] = b"value_pools_v1";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UtxoStats {
    pub txouts: u64,
    pub total_amount: i64,
}

impl UtxoStats {
    fn encode(self) -> Vec<u8> {
        let mut encoder = Encoder::new();
        encoder.write_u64_le(self.txouts);
        encoder.write_i64_le(self.total_amount);
        encoder.into_inner()
    }

    fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let txouts = decoder.read_u64_le()?;
        let total_amount = decoder.read_i64_le()?;
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(Self {
            txouts,
            total_amount,
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UtxoSetInfo {
    pub transactions: u64,
    pub txouts: u64,
    pub bytes_serialized: u64,
    pub hash_serialized: Hash256,
    pub total_amount: i64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ValuePools {
    pub sprout: i64,
    pub sapling: i64,
}

fn encode_varint(mut value: u64) -> ([u8; 10], usize) {
    let mut tmp = [0u8; 10];
    let mut len = 0usize;
    loop {
        tmp[len] = ((value & 0x7f) as u8) | if len == 0 { 0x00 } else { 0x80 };
        if value <= 0x7f {
            break;
        }
        value = (value >> 7).saturating_sub(1);
        len = len.saturating_add(1);
    }
    let mut out = [0u8; 10];
    let mut out_len = 0usize;
    for byte in tmp[..=len].iter().rev() {
        out[out_len] = *byte;
        out_len += 1;
    }
    (out, out_len)
}

fn update_hash_with_varint(hasher: &mut Sha256, value: u64) -> u64 {
    let (encoded, len) = encode_varint(value);
    hasher.update(&encoded[..len]);
    len as u64
}

fn update_hash_with_compact_size(hasher: &mut Sha256, value: u64) -> u64 {
    if value < 0xfd {
        hasher.update([value as u8]);
        return 1;
    }
    if value <= 0xffff {
        hasher.update([0xfd]);
        hasher.update((value as u16).to_le_bytes());
        return 3;
    }
    if value <= 0xffff_ffff {
        hasher.update([0xfe]);
        hasher.update((value as u32).to_le_bytes());
        return 5;
    }
    hasher.update([0xff]);
    hasher.update(value.to_le_bytes());
    9
}

impl ValuePools {
    fn encode(self) -> Vec<u8> {
        let mut encoder = Encoder::new();
        encoder.write_i64_le(self.sprout);
        encoder.write_i64_le(self.sapling);
        encoder.into_inner()
    }

    fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut decoder = Decoder::new(bytes);
        let sprout = decoder.read_i64_le()?;
        let sapling = decoder.read_i64_le()?;
        if !decoder.is_empty() {
            return Err(DecodeError::TrailingBytes);
        }
        Ok(Self { sprout, sapling })
    }
}

#[derive(Clone, Debug)]
struct ShieldedTreesCache {
    sprout_tree: SproutTree,
    sprout_root: Hash256,
    sprout_bytes: Vec<u8>,
    sapling_tree: SaplingTree,
    sapling_root: Hash256,
    sapling_bytes: Vec<u8>,
}

impl ShieldedTreesCache {
    fn load<S: KeyValueStore>(store: &S) -> Result<Self, ChainStateError> {
        let (sprout_tree, sprout_bytes) = match store.get(Column::Meta, SPROUT_TREE_KEY)? {
            Some(bytes) => (
                sprout_tree_from_bytes(&bytes)
                    .map_err(|_| ChainStateError::CorruptIndex("invalid sprout tree"))?,
                bytes,
            ),
            None => {
                let tree = empty_sprout_tree();
                let bytes = sprout_tree_to_bytes(&tree)
                    .map_err(|_| ChainStateError::CorruptIndex("invalid sprout tree"))?;
                (tree, bytes)
            }
        };
        let (sapling_tree, sapling_bytes) = match store.get(Column::Meta, SAPLING_TREE_KEY)? {
            Some(bytes) => (
                sapling_tree_from_bytes(&bytes)
                    .map_err(|_| ChainStateError::CorruptIndex("invalid sapling tree"))?,
                bytes,
            ),
            None => {
                let tree = empty_sapling_tree();
                let bytes = sapling_tree_to_bytes(&tree)
                    .map_err(|_| ChainStateError::CorruptIndex("invalid sapling tree"))?;
                (tree, bytes)
            }
        };
        Ok(Self {
            sprout_root: sprout_root_hash(&sprout_tree),
            sprout_tree,
            sprout_bytes,
            sapling_root: sapling_root_hash(&sapling_tree),
            sapling_tree,
            sapling_bytes,
        })
    }
}

impl<S: KeyValueStore> ChainState<S> {
    pub fn sapling_root(&self) -> Result<Hash256, ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        Ok(cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?
            .sapling_root)
    }

    pub fn sapling_tree_bytes(&self) -> Result<Vec<u8>, ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        Ok(cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?
            .sapling_bytes
            .clone())
    }

    pub fn empty_sprout_root() -> Hash256 {
        sprout_root_hash(&empty_sprout_tree())
    }

    pub fn current_sprout_root(&self) -> Result<Hash256, ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        let cache = cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?;
        Ok(cache.sprout_root)
    }

    pub fn sprout_commitment_count(&self) -> Result<u64, ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        let cache = cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?;
        Ok(cache.sprout_tree.size() as u64)
    }

    pub fn sapling_commitment_count(&self) -> Result<u64, ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        let cache = cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?;
        Ok(cache.sapling_tree.size() as u64)
    }

    pub fn sapling_root_after_commitments(
        &self,
        commitments: &[Hash256],
    ) -> Result<Hash256, ChainStateError> {
        if commitments.is_empty() {
            return self.sapling_root();
        }
        let mut sapling_tree = self.shielded_cache_sapling_tree()?;
        for commitment in commitments {
            let node = sapling_node_from_hash(commitment).ok_or(ChainStateError::Validation(
                ValidationError::InvalidTransaction("sapling note commitment invalid"),
            ))?;
            sapling_tree.append(node).map_err(|_| {
                ChainStateError::Validation(ValidationError::InvalidTransaction(
                    "sapling tree append failed",
                ))
            })?;
        }
        Ok(sapling_root_hash(&sapling_tree))
    }

    fn shielded_cache_snapshot(
        &self,
    ) -> Result<(Hash256, Vec<u8>, Hash256, Vec<u8>), ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        let cache = cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?;
        Ok((
            cache.sprout_root,
            cache.sprout_bytes.clone(),
            cache.sapling_root,
            cache.sapling_bytes.clone(),
        ))
    }

    fn shielded_cache_sprout_tree(&self) -> Result<SproutTree, ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        Ok(cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?
            .sprout_tree
            .clone())
    }

    fn shielded_cache_sapling_tree(&self) -> Result<SaplingTree, ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        Ok(cache
            .as_ref()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?
            .sapling_tree
            .clone())
    }

    fn update_shielded_cache(
        &self,
        sprout_bytes: Option<Vec<u8>>,
        sapling_bytes: Option<Vec<u8>>,
    ) -> Result<(), ChainStateError> {
        let mut cache = self
            .shielded_cache
            .lock()
            .map_err(|_| ChainStateError::CorruptIndex("shielded cache poisoned"))?;
        if cache.is_none() {
            *cache = Some(ShieldedTreesCache::load(&self.store)?);
        }
        let cache = cache
            .as_mut()
            .ok_or(ChainStateError::CorruptIndex("missing shielded cache"))?;

        if let Some(bytes) = sprout_bytes {
            let tree = sprout_tree_from_bytes(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid sprout tree"))?;
            cache.sprout_root = sprout_root_hash(&tree);
            cache.sprout_tree = tree;
            cache.sprout_bytes = bytes;
        }
        if let Some(bytes) = sapling_bytes {
            let tree = sapling_tree_from_bytes(&bytes)
                .map_err(|_| ChainStateError::CorruptIndex("invalid sapling tree"))?;
            cache.sapling_root = sapling_root_hash(&tree);
            cache.sapling_tree = tree;
            cache.sapling_bytes = bytes;
        }
        Ok(())
    }
}

fn fluxnode_confirm_update_type(tx: &Transaction) -> Option<u8> {
    match tx.fluxnode.as_ref()? {
        FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm))
        | FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm)) => Some(confirm.update_type),
        _ => None,
    }
}

fn fluxnode_updates_delegates(tx: &Transaction) -> bool {
    match tx.fluxnode.as_ref() {
        Some(FluxnodeTx::V6(FluxnodeTxV6::Start(start))) => {
            start.using_delegates
                && start
                    .delegates
                    .as_ref()
                    .is_some_and(|delegates| delegates.kind == FluxnodeDelegates::UPDATE)
        }
        _ => false,
    }
}

fn fluxnode_collateral(tx: &Transaction) -> Option<&OutPoint> {
    match tx.fluxnode.as_ref()? {
        FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => Some(&start.collateral),
        FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm)) => Some(&confirm.collateral),
        FluxnodeTx::V6(FluxnodeTxV6::Start(start)) => match &start.variant {
            FluxnodeStartVariantV6::Normal { collateral, .. } => Some(collateral),
            FluxnodeStartVariantV6::P2sh { collateral, .. } => Some(collateral),
        },
        FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm)) => Some(&confirm.collateral),
    }
}

fn spent_address_info(script_pubkey: &[u8]) -> (u32, [u8; 20]) {
    if script_pubkey.len() == 25
        && script_pubkey[0] == 0x76
        && script_pubkey[1] == 0xa9
        && script_pubkey[2] == 0x14
        && script_pubkey[23] == 0x88
        && script_pubkey[24] == 0xac
    {
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&script_pubkey[3..23]);
        return (1, hash);
    }
    if script_pubkey.len() == 23
        && script_pubkey[0] == 0xa9
        && script_pubkey[1] == 0x14
        && script_pubkey[22] == 0x87
    {
        let mut hash = [0u8; 20];
        hash.copy_from_slice(&script_pubkey[2..22]);
        return (2, hash);
    }
    (0, [0u8; 20])
}

fn money_range(value: i64) -> bool {
    (0..=MAX_MONEY).contains(&value)
}

fn tx_value_out(tx: &Transaction) -> Result<i64, ChainStateError> {
    let mut total = 0i64;
    for output in &tx.vout {
        if output.value < 0 || output.value > MAX_MONEY {
            return Err(ChainStateError::ValueOutOfRange);
        }
        total = total
            .checked_add(output.value)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if !money_range(total) {
            return Err(ChainStateError::ValueOutOfRange);
        }
    }

    if tx.value_balance <= 0 {
        let balance = -tx.value_balance;
        total = total
            .checked_add(balance)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if !money_range(balance) || !money_range(total) {
            return Err(ChainStateError::ValueOutOfRange);
        }
    }

    for joinsplit in &tx.join_splits {
        total = total
            .checked_add(joinsplit.vpub_old)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if !money_range(joinsplit.vpub_old) || !money_range(total) {
            return Err(ChainStateError::ValueOutOfRange);
        }
    }

    Ok(total)
}

fn tx_shielded_value_in(tx: &Transaction) -> Result<i64, ChainStateError> {
    let mut total = 0i64;
    if tx.value_balance >= 0 {
        total = total
            .checked_add(tx.value_balance)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if !money_range(tx.value_balance) || !money_range(total) {
            return Err(ChainStateError::ValueOutOfRange);
        }
    }

    for joinsplit in &tx.join_splits {
        total = total
            .checked_add(joinsplit.vpub_new)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        if !money_range(joinsplit.vpub_new) || !money_range(total) {
            return Err(ChainStateError::ValueOutOfRange);
        }
    }
    Ok(total)
}

fn value_pool_deltas(block: &Block) -> Result<(i64, i64), ChainStateError> {
    let mut sprout_delta = 0i64;
    let mut sapling_delta = 0i64;
    for tx in &block.transactions {
        sapling_delta = sapling_delta
            .checked_sub(tx.value_balance)
            .ok_or(ChainStateError::ValueOutOfRange)?;
        for joinsplit in &tx.join_splits {
            sprout_delta = sprout_delta
                .checked_add(joinsplit.vpub_old)
                .and_then(|value| value.checked_sub(joinsplit.vpub_new))
                .ok_or(ChainStateError::ValueOutOfRange)?;
        }
    }
    Ok((sprout_delta, sapling_delta))
}

fn block_bits_from_params(params: &ConsensusParams) -> u32 {
    fluxd_pow::difficulty::target_to_compact(&params.pow_limit)
}

fn current_time_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn collect_headers<S: KeyValueStore>(
    state: &ChainState<S>,
    tip_hash: &fluxd_consensus::Hash256,
    count: usize,
    pending: Option<&HashMap<Hash256, HeaderEntry>>,
) -> Result<Vec<HeaderInfo>, ChainStateError> {
    let mut headers = Vec::new();
    let mut current = *tip_hash;
    for _ in 0..count {
        let entry = header_entry_with_pending(state, pending, &current)?
            .ok_or(ChainStateError::MissingHeader)?;
        headers.push(HeaderInfo {
            height: entry.height as i64,
            time: entry.time as i64,
            bits: entry.bits,
        });
        if entry.height == 0 {
            break;
        }
        current = entry.prev_hash;
    }
    headers.reverse();
    Ok(headers)
}

fn median_time_past(headers: &[HeaderInfo]) -> i64 {
    let mut times: Vec<i64> = headers.iter().map(|header| header.time).collect();
    times.sort_unstable();
    times[times.len() / 2]
}

fn last_checkpoint_on_chain<S: KeyValueStore>(
    state: &ChainState<S>,
    params: &ConsensusParams,
    best_block_height: i32,
) -> Option<fluxd_consensus::params::Checkpoint> {
    params
        .checkpoints
        .iter()
        .rev()
        .find(|checkpoint| {
            checkpoint.height <= best_block_height
                && state
                    .header_entry(&checkpoint.hash)
                    .ok()
                    .flatten()
                    .is_some()
        })
        .copied()
}

fn expected_pon_bits<S: KeyValueStore>(
    state: &ChainState<S>,
    prev_hash: &fluxd_consensus::Hash256,
    height: i32,
    params: &ConsensusParams,
    pending: Option<&HashMap<Hash256, HeaderEntry>>,
) -> Result<u32, ChainStateError> {
    let prev_entry = header_entry_with_pending(state, pending, prev_hash)?
        .ok_or(ChainStateError::MissingHeader)?;

    let activation_height = params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
    let lookback_window = params.pon_difficulty_window as i32;
    if height < activation_height {
        return Ok(prev_entry.bits);
    }

    let pon_start_bits = fluxd_pow::difficulty::target_to_compact(&params.pon_start_limit);
    if height < activation_height + lookback_window {
        return Ok(pon_start_bits);
    }

    let window = params.pon_difficulty_window as usize;
    let chain = collect_headers(state, prev_hash, window, pending)?;
    if chain.len() < window {
        return Ok(pon_start_bits);
    }

    let first = chain.first().expect("checked length");
    let last = chain.last().expect("checked length");

    let mut actual_timespan = last.time - first.time;
    let target_timespan = (lookback_window as i64 - 1) * params.pon_target_spacing;
    if target_timespan <= 0 {
        return Ok(fluxd_pow::difficulty::target_to_compact(&params.pon_limit));
    }

    let min_timespan = target_timespan * 4 / 5;
    let max_timespan = target_timespan * 5 / 4;
    if actual_timespan < min_timespan {
        actual_timespan = min_timespan;
    }
    if actual_timespan > max_timespan {
        actual_timespan = max_timespan;
    }

    let prev_target = fluxd_pow::difficulty::compact_to_u256(prev_entry.bits)
        .map_err(|_| ChainStateError::InvalidHeader("invalid pon target"))?;
    if prev_target.is_zero() {
        return Ok(fluxd_pow::difficulty::target_to_compact(&params.pon_limit));
    }

    let mut next_target = prev_target / primitive_types::U256::from(target_timespan as u64);
    next_target *= primitive_types::U256::from(actual_timespan as u64);

    let max_target = primitive_types::U256::from_little_endian(&params.pon_limit);
    if next_target > max_target {
        next_target = max_target;
    }
    if next_target.is_zero() {
        next_target = max_target;
    }

    Ok(fluxd_pow::difficulty::u256_to_compact(next_target))
}

fn header_entry_with_pending<S: KeyValueStore>(
    state: &ChainState<S>,
    pending: Option<&HashMap<Hash256, HeaderEntry>>,
    hash: &Hash256,
) -> Result<Option<HeaderEntry>, ChainStateError> {
    if let Some(pending) = pending {
        if let Some(entry) = pending.get(hash) {
            return Ok(Some(entry.clone()));
        }
    }
    state.header_entry(hash)
}

#[inline]
fn hash256_to_hex_bytes(hash: &Hash256) -> [u8; 64] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 64];
    for (i, &byte) in hash.iter().rev().enumerate() {
        out[i * 2] = HEX[(byte >> 4) as usize];
        out[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    out
}

fn hash256_to_hex(hash: &Hash256) -> String {
    let bytes = hash256_to_hex_bytes(hash);
    std::str::from_utf8(&bytes).expect("ascii hex").to_string()
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        let _ = write!(out, "{:02x}", byte);
    }
    out
}

fn outpoint_to_string(outpoint: &OutPoint) -> String {
    format!("{}:{}", hash256_to_hex(&outpoint.hash), outpoint.index)
}

fn check_coinbase_funding(
    tx: &Transaction,
    height: i32,
    params: &ChainParams,
) -> Result<(), ChainStateError> {
    let consensus = &params.consensus;
    let network = params.network;

    if network_upgrade_active(height, &consensus.upgrades, UpgradeIndex::Pon) {
        let min_dev = min_dev_fund_amount(height, consensus);
        if min_dev > 0 {
            let dev_script = address_to_script_pubkey(params.funding.dev_fund_address, network)
                .map_err(|_| {
                    ChainStateError::Validation(ValidationError::InvalidTransaction(
                        "invalid dev fund address",
                    ))
                })?;
            let found = tx
                .vout
                .iter()
                .any(|out| out.script_pubkey == dev_script && out.value >= min_dev);
            if !found {
                return Err(ChainStateError::Validation(
                    ValidationError::InvalidTransaction("coinbase missing dev fund payment"),
                ));
            }
        }
    }

    let exchange_amount = exchange_fund_amount(height, &params.funding);
    if exchange_amount > 0 {
        let exchange_script = address_to_script_pubkey(params.funding.exchange_address, network)
            .map_err(|_| {
                ChainStateError::Validation(ValidationError::InvalidTransaction(
                    "invalid exchange address",
                ))
            })?;
        let found = tx
            .vout
            .iter()
            .any(|out| out.script_pubkey == exchange_script && out.value == exchange_amount);
        if !found {
            return Err(ChainStateError::Validation(
                ValidationError::InvalidTransaction("coinbase missing exchange funding"),
            ));
        }
    }

    let foundation_amount = foundation_fund_amount(height, &params.funding);
    if foundation_amount > 0 {
        let foundation_script =
            address_to_script_pubkey(params.funding.foundation_address, network).map_err(|_| {
                ChainStateError::Validation(ValidationError::InvalidTransaction(
                    "invalid foundation address",
                ))
            })?;
        let found = tx
            .vout
            .iter()
            .any(|out| out.script_pubkey == foundation_script && out.value == foundation_amount);
        if !found {
            return Err(ChainStateError::Validation(
                ValidationError::InvalidTransaction("coinbase missing foundation funding"),
            ));
        }
    }

    if is_swap_pool_interval(height as i64, &params.swap_pool) {
        let swap_amount = swap_pool_amount(height as i64, &params.swap_pool);
        let swap_script =
            address_to_script_pubkey(params.swap_pool.address, network).map_err(|_| {
                ChainStateError::Validation(ValidationError::InvalidTransaction(
                    "invalid swap pool address",
                ))
            })?;
        let found = tx
            .vout
            .iter()
            .any(|out| out.script_pubkey == swap_script && out.value == swap_amount);
        if !found {
            return Err(ChainStateError::Validation(
                ValidationError::InvalidTransaction("coinbase missing swap pool funding"),
            ));
        }
    }

    Ok(())
}

fn ensure_fluxnode_collateral_mature(
    collateral_height: u32,
    height: i32,
) -> Result<(), ChainStateError> {
    if height < 0 {
        return Ok(());
    }
    let age = height
        .checked_sub(collateral_height as i32)
        .unwrap_or_default();
    if age < FLUXNODE_MIN_CONFIRMATION_DETERMINISTIC {
        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode collateral too new",
        )));
    }
    Ok(())
}

fn fluxnode_confirm_expiration_count(height: i32, consensus: &ConsensusParams) -> u32 {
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

#[cfg(test)]
fn fluxnode_confirm_expire_height(last_confirmed_height: u32, consensus: &ConsensusParams) -> u32 {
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

fn checked_add_chainwork(
    prev: primitive_types::U256,
    work: primitive_types::U256,
) -> Result<primitive_types::U256, ChainStateError> {
    prev.checked_add(work)
        .ok_or(ChainStateError::InvalidHeader("chainwork overflow"))
}

#[cfg(test)]
fn fluxnode_confirm_expired_for_pay_height(
    pay_height: u32,
    last_confirmed_height: u32,
    consensus: &ConsensusParams,
) -> bool {
    if pay_height <= last_confirmed_height {
        return false;
    }
    pay_height >= fluxnode_confirm_expire_height(last_confirmed_height, consensus)
}

fn is_p2sh_fluxnode_pubkey(pubkey: &[u8], params: &ChainParams) -> bool {
    if pubkey.is_empty() {
        return false;
    }
    params.fluxnode.p2sh_public_keys.iter().any(|entry| {
        hex_to_bytes_cached(entry.key).is_some_and(|expected| expected.as_ref() == pubkey)
    })
}

fn validate_fluxnode_collateral_script(
    script_pubkey: &[u8],
    height: i32,
    collateral_pubkey: &[u8],
    sig_time: u32,
    params: &ChainParams,
    redeem_script: Option<&[u8]>,
) -> Result<(), ChainStateError> {
    // Matches C++ CCoinsViewCache::CheckFluxnodeTxInput (`coins.cpp:656-675`):
    // legacy foundation P2SH signing pubkeys are only valid in [Halving, P2ShNodes).
    if is_p2sh_fluxnode_pubkey(collateral_pubkey, params) {
        if !network_upgrade_active(height, &params.consensus.upgrades, UpgradeIndex::Halving) {
            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode p2sh collateral key before halving activation",
            )));
        }
        if network_upgrade_active(height, &params.consensus.upgrades, UpgradeIndex::P2ShNodes) {
            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                "legacy fluxnode p2sh collateral key retired after p2sh nodes activation",
            )));
        }
    }

    if let Some(script_hash) = script_p2sh_hash(script_pubkey) {
        if let Some(redeem_script) = redeem_script {
            if hash160(redeem_script) != script_hash {
                return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                    "fluxnode p2sh redeem script hash mismatch",
                )));
            }
            return Ok(());
        }

        let key = select_timed_pubkey(params.fluxnode.p2sh_public_keys, sig_time).ok_or({
            ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode p2sh signing key missing",
            ))
        })?;
        let expected = hex_to_bytes_cached(key.key).ok_or({
            ChainStateError::Validation(ValidationError::Fluxnode(
                "invalid fluxnode p2sh signing pubkey",
            ))
        })?;
        if collateral_pubkey != expected.as_ref() {
            return Err(ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode p2sh collateral pubkey mismatch",
            )));
        }
        return Ok(());
    }

    let Some(pubkey_hash) = script_p2pkh_hash(script_pubkey) else {
        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode collateral script unsupported",
        )));
    };
    if collateral_pubkey.is_empty() {
        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode collateral pubkey missing",
        )));
    }
    if hash160(collateral_pubkey) != pubkey_hash {
        return Err(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode collateral pubkey does not match script",
        )));
    }
    Ok(())
}

fn script_p2pkh_hash(script: &[u8]) -> Option<[u8; 20]> {
    if script.len() != 25 {
        return None;
    }
    if script[0] != 0x76
        || script[1] != 0xa9
        || script[2] != 0x14
        || script[23] != 0x88
        || script[24] != 0xac
    {
        return None;
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&script[3..23]);
    Some(out)
}

fn script_p2sh_hash(script: &[u8]) -> Option<[u8; 20]> {
    if script.len() != 23 {
        return None;
    }
    if script[0] != 0xa9 || script[1] != 0x14 || script[22] != 0x87 {
        return None;
    }
    let mut out = [0u8; 20];
    out.copy_from_slice(&script[2..22]);
    Some(out)
}

fn select_timed_pubkey(
    keys: &[fluxd_consensus::TimedPublicKey],
    time: u32,
) -> Option<fluxd_consensus::TimedPublicKey> {
    keys.iter()
        .rev()
        .find(|key| time >= key.valid_from)
        .or_else(|| keys.first())
        .copied()
}

fn hex_to_bytes(input: &str) -> Option<Vec<u8>> {
    let mut hex = input.trim();
    if let Some(stripped) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
        hex = stripped;
    }
    if hex.len() % 2 == 1 {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let mut iter = hex.as_bytes().iter().copied();
    while let (Some(high), Some(low)) = (iter.next(), iter.next()) {
        let high = (high as char).to_digit(16)? as u8;
        let low = (low as char).to_digit(16)? as u8;
        bytes.push(high << 4 | low);
    }
    Some(bytes)
}

fn hex_to_bytes_cached(input: &'static str) -> Option<Arc<[u8]>> {
    let cache = HEX_BYTES_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut cache) = cache.lock() {
        if let Some(bytes) = cache.get(input) {
            return Some(Arc::clone(bytes));
        }
        let bytes = hex_to_bytes(input)?;
        let bytes = Arc::from(bytes.into_boxed_slice());
        cache.insert(input, Arc::clone(&bytes));
        return Some(bytes);
    }
    let bytes = hex_to_bytes(input)?;
    Some(Arc::from(bytes.into_boxed_slice()))
}

fn read_script_op<'a>(script: &'a [u8], cursor: &mut usize) -> Option<(u8, &'a [u8])> {
    const OP_PUSHDATA1: u8 = 0x4c;
    const OP_PUSHDATA2: u8 = 0x4d;
    const OP_PUSHDATA4: u8 = 0x4e;

    let op = *script.get(*cursor)?;
    *cursor += 1;
    if op <= OP_PUSHDATA4 {
        let len = if op < OP_PUSHDATA1 {
            op as usize
        } else if op == OP_PUSHDATA1 {
            let len = *script.get(*cursor)? as usize;
            *cursor += 1;
            len
        } else if op == OP_PUSHDATA2 {
            let bytes = script.get(*cursor..*cursor + 2)?;
            *cursor += 2;
            u16::from_le_bytes([bytes[0], bytes[1]]) as usize
        } else {
            let bytes = script.get(*cursor..*cursor + 4)?;
            *cursor += 4;
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize
        };
        let data = script.get(*cursor..*cursor + len)?;
        *cursor += len;
        Some((op, data))
    } else {
        Some((op, &[]))
    }
}

fn decode_small_int(op: u8) -> Option<u8> {
    const OP_0: u8 = 0x00;
    const OP_1: u8 = 0x51;
    const OP_16: u8 = 0x60;
    if op == OP_0 {
        Some(0)
    } else if (OP_1..=OP_16).contains(&op) {
        Some(op - OP_1 + 1)
    } else {
        None
    }
}

fn is_valid_cpubkey(bytes: &[u8]) -> bool {
    (bytes.len() == 33 && matches!(bytes[0], 0x02 | 0x03))
        || (bytes.len() == 65 && matches!(bytes[0], 0x04 | 0x06 | 0x07))
}

fn filter_valid_cpubkeys(pubkeys: Vec<Vec<u8>>) -> Option<Vec<Vec<u8>>> {
    let valid: Vec<Vec<u8>> = pubkeys
        .into_iter()
        .filter(|pk| is_valid_cpubkey(pk))
        .collect();
    if valid.is_empty() {
        None
    } else {
        Some(valid)
    }
}

/// Matches C++ `Solver` (`TX_MULTISIG` template in `script/standard.cpp:80-158`):
/// `OP_SMALLINTEGER <33..=65 byte pubkeys...> OP_SMALLINTEGER OP_CHECKMULTISIG`
/// with `1 <= m <= n <= 16` and exact key count `n`.
fn parse_multisig_redeem_script(script: &[u8]) -> Option<Vec<Vec<u8>>> {
    const OP_PUSHDATA4: u8 = 0x4e;
    const OP_CHECKMULTISIG: u8 = 0xae;

    let mut cursor = 0usize;
    let (m_op, _) = read_script_op(script, &mut cursor)?;
    let required = decode_small_int(m_op)?;

    let mut pubkeys: Vec<Vec<u8>> = Vec::new();
    let (mut op, mut data) = read_script_op(script, &mut cursor)?;
    while op <= OP_PUSHDATA4 && (33..=65).contains(&data.len()) {
        pubkeys.push(data.to_vec());
        let next = read_script_op(script, &mut cursor)?;
        op = next.0;
        data = next.1;
    }

    let total = decode_small_int(op)?;
    let (check_op, _) = read_script_op(script, &mut cursor)?;
    if check_op != OP_CHECKMULTISIG || cursor != script.len() {
        return None;
    }
    if required < 1 || total < 1 || required > total || pubkeys.len() != total as usize {
        return None;
    }
    Some(pubkeys)
}

fn fluxnode_start_operator_pubkey(tx: &Transaction) -> Option<(OutPoint, Vec<u8>)> {
    let fluxnode = tx.fluxnode.as_ref()?;
    match fluxnode {
        FluxnodeTx::V5(FluxnodeTxV5::Start(start)) => {
            Some((start.collateral.clone(), start.pubkey.clone()))
        }
        FluxnodeTx::V6(FluxnodeTxV6::Start(start)) => match &start.variant {
            FluxnodeStartVariantV6::Normal {
                collateral, pubkey, ..
            } => Some((collateral.clone(), pubkey.clone())),
            FluxnodeStartVariantV6::P2sh {
                collateral, pubkey, ..
            } => Some((collateral.clone(), pubkey.clone())),
        },
        _ => None,
    }
}

fn fluxnode_confirm_message(confirm: &FluxnodeConfirmTx) -> Vec<u8> {
    use std::fmt::Write;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut prefix = [0u8; 10];
    // First 10 hex chars of display-order hash = last 5 bytes in reverse order.
    for (i, &byte) in confirm.collateral.hash[27..32].iter().rev().enumerate() {
        prefix[i * 2] = HEX[(byte >> 4) as usize];
        prefix[i * 2 + 1] = HEX[(byte & 0x0f) as usize];
    }
    let prefix_str = std::str::from_utf8(&prefix).expect("ascii hex");
    let mut msg = String::with_capacity(64);
    let _ = write!(
        msg,
        "COutPoint({}, {}){}{}{}",
        prefix_str,
        confirm.collateral.index,
        confirm.collateral.index,
        confirm.update_type,
        confirm.sig_time
    );
    msg.into_bytes()
}

fn fluxnode_benchmark_message(confirm: &FluxnodeConfirmTx) -> Vec<u8> {
    use std::io::Write;
    let ip_bytes = confirm.ip_bytes();
    let mut msg = Vec::with_capacity(confirm.sig.len() + 32 + ip_bytes.len());
    msg.extend_from_slice(&confirm.sig);
    let _ = write!(
        msg,
        "{}{}",
        confirm.benchmark_tier, confirm.benchmark_sig_time
    );
    msg.extend_from_slice(ip_bytes);
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::money::COIN;
    use fluxd_consensus::params::{chain_params, Network};
    use fluxd_consensus::rewards::min_dev_fund_amount;
    use fluxd_consensus::upgrades::UpgradeIndex;
    use fluxd_consensus::TimedPublicKey;
    use fluxd_primitives::block::{Block, BlockHeader, CURRENT_VERSION};
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{
        FluxnodeConfirmTx, FluxnodeStartV5, FluxnodeTx, FluxnodeTxV5, Transaction, TxIn, TxOut,
        FLUXNODE_TX_VERSION, SAPLING_VERSION_GROUP_ID,
    };
    use fluxd_script::message::signed_message_hash;
    use fluxd_storage::memory::MemoryStore;
    use fluxd_storage::WriteBatch;
    use secp256k1::ecdsa::RecoverableSignature;
    use secp256k1::{Message, Secp256k1, SecretKey};
    use std::sync::Arc;

    #[test]
    fn serialize_varint_matches_fluxd() {
        let cases: &[(u64, &[u8])] = &[
            (0, &[0x00]),
            (1, &[0x01]),
            (127, &[0x7f]),
            (128, &[0x80, 0x00]),
            (255, &[0x80, 0x7f]),
            (16_383, &[0xfe, 0x7f]),
            (16_384, &[0xff, 0x00]),
            (16_511, &[0xff, 0x7f]),
            (16_512, &[0x80, 0x80, 0x00]),
            (65_535, &[0x82, 0xfe, 0x7f]),
            (4_294_967_296, &[0x8e, 0xfe, 0xfe, 0xff, 0x00]),
        ];

        for (value, expected) in cases {
            let (encoded, len) = encode_varint(*value);
            assert_eq!(&encoded[..len], *expected);
        }
    }

    fn make_tx(vin: Vec<TxIn>, vout: Vec<TxOut>) -> Transaction {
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

    fn make_test_secret_key(last_byte: u8) -> SecretKey {
        let mut bytes = [0u8; 32];
        bytes[31] = last_byte;
        SecretKey::from_slice(&bytes).expect("secret key")
    }

    fn encode_compact(sig: &RecoverableSignature, compressed: bool) -> [u8; 65] {
        let (rec_id, bytes) = sig.serialize_compact();
        let mut out = [0u8; 65];
        let header = 27u8 + (rec_id.to_i32() as u8) + if compressed { 4 } else { 0 };
        out[0] = header;
        out[1..].copy_from_slice(&bytes);
        out
    }

    fn p2pkh_script_for_pubkey(pubkey: &[u8]) -> Vec<u8> {
        let hash = hash160(pubkey);
        let mut script = Vec::with_capacity(25);
        script.extend_from_slice(&[0x76, 0xa9, 0x14]);
        script.extend_from_slice(&hash);
        script.extend_from_slice(&[0x88, 0xac]);
        script
    }

    #[test]
    fn fluxnode_payee_ordering_matches_cpp_unpaid_before_paid_on_equal_height() {
        fn record(
            hash_byte: u8,
            index: u32,
            confirmed_height: u32,
            last_paid_height: u32,
        ) -> FluxnodeRecord {
            FluxnodeRecord {
                collateral: OutPoint {
                    hash: [hash_byte; 32],
                    index,
                },
                status: if confirmed_height > 0 {
                    FluxnodeStatus::Confirmed
                } else {
                    FluxnodeStatus::Started
                },
                tier: 1,
                start_height: 1,
                confirmed_height,
                last_confirmed_height: confirmed_height,
                last_paid_height,
                collateral_value: 0,
                operator_pubkey: KeyId([0u8; 32]),
                collateral_pubkey: None,
                p2sh_script: None,
                delegates: None,
                ip: String::new(),
                ip_raw: None,
            }
        }

        let unpaid = record(0xff, 1, 100, 0);
        let paid = record(0x00, 1, 50, 100);
        let unpaid_key = FluxnodePayeeKey::from_record(&unpaid).expect("unpaid key");
        let paid_key = FluxnodePayeeKey::from_record(&paid).expect("paid key");
        assert!(unpaid_key < paid_key);

        let unpaid_a = record(0x01, 1, 100, 0);
        let unpaid_b = record(0x02, 1, 100, 0);
        let unpaid_a_key = FluxnodePayeeKey::from_record(&unpaid_a).expect("unpaid a key");
        let unpaid_b_key = FluxnodePayeeKey::from_record(&unpaid_b).expect("unpaid b key");
        assert!(unpaid_a_key < unpaid_b_key);
    }

    #[test]
    fn fluxnode_confirm_expiration_respects_upgrade_changes() {
        let params = chain_params(Network::Mainnet);
        let pon_height =
            params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height as u32;

        let pre_pon_old = pon_height.saturating_sub(344);
        let pre_pon_recent = pon_height.saturating_sub(10);
        let pay_height = pon_height.saturating_add(264);

        let expire_old = fluxnode_confirm_expire_height(pre_pon_old, &params.consensus);
        assert!(expire_old < pon_height);
        assert!(fluxnode_confirm_expired_for_pay_height(
            pay_height,
            pre_pon_old,
            &params.consensus
        ));

        let expire_recent = fluxnode_confirm_expire_height(pre_pon_recent, &params.consensus);
        assert!(expire_recent > pon_height);
        assert!(!fluxnode_confirm_expired_for_pay_height(
            pay_height,
            pre_pon_recent,
            &params.consensus
        ));
    }

    #[test]
    fn coinbase_funding_does_not_require_dev_fund_pre_pon() {
        let params = chain_params(Network::Mainnet);
        let height = params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height - 1;
        let tx = make_tx(
            vec![],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        check_coinbase_funding(&tx, height, &params).expect("pre-pon coinbase funding ok");
    }

    #[test]
    fn coinbase_funding_requires_dev_fund_at_pon_activation() {
        let params = chain_params(Network::Mainnet);
        let height = params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height;
        let required = min_dev_fund_amount(height, &params.consensus);
        assert!(required > 0);

        let tx = make_tx(
            vec![],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        let err = check_coinbase_funding(&tx, height, &params).expect_err("missing dev fund");
        match err {
            ChainStateError::Validation(ValidationError::InvalidTransaction(message)) => {
                assert_eq!(message, "coinbase missing dev fund payment");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let dev_script = fluxd_primitives::address_to_script_pubkey(
            params.funding.dev_fund_address,
            params.network,
        )
        .expect("dev fund script");
        let tx = make_tx(
            vec![],
            vec![
                TxOut {
                    value: required,
                    script_pubkey: dev_script,
                },
                TxOut {
                    value: 0,
                    script_pubkey: vec![0x51],
                },
            ],
        );
        check_coinbase_funding(&tx, height, &params).expect("dev fund coinbase funding ok");
    }

    #[test]
    fn coinbase_funding_requires_exchange_payment_at_exchange_height() {
        let params = chain_params(Network::Mainnet);
        let height = params.funding.exchange_height as i32;

        let tx = make_tx(
            vec![],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        let err = check_coinbase_funding(&tx, height, &params).expect_err("missing exchange fund");
        match err {
            ChainStateError::Validation(ValidationError::InvalidTransaction(message)) => {
                assert_eq!(message, "coinbase missing exchange funding");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let exchange_script = fluxd_primitives::address_to_script_pubkey(
            params.funding.exchange_address,
            params.network,
        )
        .expect("exchange script");
        let tx = make_tx(
            vec![],
            vec![
                TxOut {
                    value: params.funding.exchange_amount,
                    script_pubkey: exchange_script,
                },
                TxOut {
                    value: 0,
                    script_pubkey: vec![0x51],
                },
            ],
        );
        check_coinbase_funding(&tx, height, &params).expect("exchange funding ok");
    }

    #[test]
    fn coinbase_funding_requires_foundation_payment_at_foundation_height() {
        let params = chain_params(Network::Mainnet);
        let height = params.funding.foundation_height as i32;

        let tx = make_tx(
            vec![],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        let err =
            check_coinbase_funding(&tx, height, &params).expect_err("missing foundation fund");
        match err {
            ChainStateError::Validation(ValidationError::InvalidTransaction(message)) => {
                assert_eq!(message, "coinbase missing foundation funding");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let foundation_script = fluxd_primitives::address_to_script_pubkey(
            params.funding.foundation_address,
            params.network,
        )
        .expect("foundation script");
        let tx = make_tx(
            vec![],
            vec![
                TxOut {
                    value: params.funding.foundation_amount,
                    script_pubkey: foundation_script,
                },
                TxOut {
                    value: 0,
                    script_pubkey: vec![0x51],
                },
            ],
        );
        check_coinbase_funding(&tx, height, &params).expect("foundation funding ok");
    }

    #[test]
    fn coinbase_funding_requires_swap_pool_payment_at_swap_pool_start_height() {
        let params = chain_params(Network::Mainnet);
        let height = params.swap_pool.start_height as i32;

        let tx = make_tx(
            vec![],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        let err = check_coinbase_funding(&tx, height, &params).expect_err("missing swap pool");
        match err {
            ChainStateError::Validation(ValidationError::InvalidTransaction(message)) => {
                assert_eq!(message, "coinbase missing swap pool funding");
            }
            other => panic!("unexpected error: {other:?}"),
        }

        let swap_script =
            fluxd_primitives::address_to_script_pubkey(params.swap_pool.address, params.network)
                .expect("swap pool script");
        let tx = make_tx(
            vec![],
            vec![
                TxOut {
                    value: params.swap_pool.amount,
                    script_pubkey: swap_script,
                },
                TxOut {
                    value: 0,
                    script_pubkey: vec![0x51],
                },
            ],
        );
        check_coinbase_funding(&tx, height, &params).expect("swap pool funding ok");
    }

    #[test]
    fn coinbase_maturity_rejects_premature_spend() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut params = chain_params(Network::Regtest);
        let now = current_time_secs() as u32;

        let header0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: now,
            bits: block_bits_from_params(&params.consensus),
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = header0.hash();
        params.consensus.hash_genesis_block = hash0;
        params.consensus.checkpoints = vec![fluxd_consensus::params::Checkpoint {
            height: 0,
            hash: hash0,
        }];

        let header1 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: hash0,
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: now + 1,
            bits: header0.bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };

        let mut header_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[header0.clone(), header1.clone()],
                &params.consensus,
                &mut header_batch,
                false,
            )
            .expect("insert headers");
        chainstate
            .commit_batch(header_batch)
            .expect("commit headers");

        let coinbase0 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 50,
                script_pubkey: vec![0x51],
            }],
        );
        let block0 = Block {
            header: header0,
            transactions: vec![coinbase0.clone()],
        };
        let flags = ValidationFlags::default();
        let batch = chainstate
            .connect_block(&block0, 0, &params, &flags, true, None, None, None, None)
            .expect("connect block 0");
        chainstate.commit_batch(batch).expect("commit block 0");

        let coinbase0_txid = coinbase0.txid().expect("coinbase txid");
        let spend_tx = make_tx(
            vec![TxIn {
                prevout: OutPoint {
                    hash: coinbase0_txid,
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: 0,
            }],
            vec![TxOut {
                value: 50,
                script_pubkey: vec![0x52],
            }],
        );
        let coinbase1 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        let block1 = Block {
            header: header1,
            transactions: vec![coinbase1, spend_tx],
        };

        let err = chainstate
            .connect_block(&block1, 1, &params, &flags, true, None, None, None, None)
            .expect_err("premature spend rejected");
        match err {
            ChainStateError::Validation(ValidationError::InvalidTransaction(message)) => {
                assert_eq!(message, "premature spend of coinbase");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    fn test_hash(height: u8) -> Hash256 {
        [height; 32]
    }

    fn make_header_entry(prev_hash: Hash256, height: i32, time: u32, bits: u32) -> HeaderEntry {
        HeaderEntry {
            prev_hash,
            skip_hash: [0u8; 32],
            height,
            time,
            bits,
            chainwork: [0u8; 32],
            status: status_with_header(0),
        }
    }

    #[test]
    fn pon_expected_bits_uses_start_limit_until_window_complete() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut params = chain_params(Network::Mainnet).consensus;
        let activation_height = 100;
        params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = activation_height;

        let start_bits = fluxd_pow::difficulty::target_to_compact(&params.pon_start_limit);
        let prev_hash = test_hash((activation_height - 1) as u8);
        let prev_entry = make_header_entry([0u8; 32], activation_height - 1, 1_000_000, 0x1e7fffff);
        let pending = HashMap::from([(prev_hash, prev_entry)]);

        let bits = expected_pon_bits(
            &chainstate,
            &prev_hash,
            activation_height,
            &params,
            Some(&pending),
        )
        .expect("expected bits");
        assert_eq!(bits, start_bits);

        let bits = expected_pon_bits(
            &chainstate,
            &prev_hash,
            activation_height + params.pon_difficulty_window as i32 - 1,
            &params,
            Some(&pending),
        )
        .expect("expected bits");
        assert_eq!(bits, start_bits);
    }

    #[test]
    fn pon_expected_bits_adjusts_harder_for_fast_blocks() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut params = chain_params(Network::Mainnet).consensus;
        let activation_height = 100;
        params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = activation_height;

        let window = params.pon_difficulty_window as i32;
        let start_bits = fluxd_pow::difficulty::target_to_compact(&params.pon_start_limit);
        let target_timespan = (window as i64 - 1) * params.pon_target_spacing;

        let mut pending: HashMap<Hash256, HeaderEntry> = HashMap::new();
        let base_time = 1_000_000u32;

        for height in (activation_height - 1)..=(activation_height + window - 1) {
            let hash = test_hash(height as u8);
            let prev_hash = if height == activation_height - 1 {
                [0u8; 32]
            } else {
                test_hash((height - 1) as u8)
            };
            let time = if height < activation_height {
                base_time
            } else {
                let offset = height - activation_height;
                base_time + (offset as u32) * (params.pon_target_spacing as u32 / 2)
            };
            let bits = if height < activation_height {
                0x1e7fffff
            } else {
                start_bits
            };
            pending.insert(hash, make_header_entry(prev_hash, height, time, bits));
        }

        let prev_hash = test_hash((activation_height + window - 1) as u8);
        let adjusted_bits = expected_pon_bits(
            &chainstate,
            &prev_hash,
            activation_height + window,
            &params,
            Some(&pending),
        )
        .expect("expected bits");

        let start_target = fluxd_pow::difficulty::compact_to_u256(start_bits).expect("start");
        let adjusted_target = fluxd_pow::difficulty::compact_to_u256(adjusted_bits).expect("adj");
        assert!(target_timespan > 0);
        assert!(adjusted_target < start_target);
    }

    #[test]
    fn pon_expected_bits_adjusts_easier_for_slow_blocks() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut params = chain_params(Network::Mainnet).consensus;
        let activation_height = 100;
        params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = activation_height;

        let window = params.pon_difficulty_window as i32;
        let start_bits = fluxd_pow::difficulty::target_to_compact(&params.pon_start_limit);
        let max_target = primitive_types::U256::from_little_endian(&params.pon_limit);

        let mut pending: HashMap<Hash256, HeaderEntry> = HashMap::new();
        let base_time = 1_000_000u32;

        for height in (activation_height - 1)..=(activation_height + window - 1) {
            let hash = test_hash(height as u8);
            let prev_hash = if height == activation_height - 1 {
                [0u8; 32]
            } else {
                test_hash((height - 1) as u8)
            };
            let time = if height < activation_height {
                base_time
            } else {
                let offset = height - activation_height;
                base_time + (offset as u32) * (params.pon_target_spacing as u32 * 2)
            };
            let bits = if height < activation_height {
                0x1e7fffff
            } else {
                start_bits
            };
            pending.insert(hash, make_header_entry(prev_hash, height, time, bits));
        }

        let prev_hash = test_hash((activation_height + window - 1) as u8);
        let adjusted_bits = expected_pon_bits(
            &chainstate,
            &prev_hash,
            activation_height + window,
            &params,
            Some(&pending),
        )
        .expect("expected bits");

        let start_target = fluxd_pow::difficulty::compact_to_u256(start_bits).expect("start");
        let adjusted_target = fluxd_pow::difficulty::compact_to_u256(adjusted_bits).expect("adj");
        assert!(adjusted_target > start_target);
        assert!(adjusted_target <= max_target);
    }

    #[test]
    fn pon_expected_bits_stabilizes_under_perfect_timing() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut params = chain_params(Network::Mainnet).consensus;
        let activation_height = 100;
        params.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = activation_height;

        let last_height = activation_height + 120;
        let base_time = 1_000_000i64;
        let mut pending: HashMap<Hash256, HeaderEntry> = HashMap::new();

        for height in 0..activation_height {
            let hash = test_hash(height as u8);
            let prev_hash = if height == 0 {
                [0u8; 32]
            } else {
                test_hash((height - 1) as u8)
            };
            let time = base_time + (height as i64) * params.pow_target_spacing;
            pending.insert(
                hash,
                make_header_entry(prev_hash, height, time as u32, 0x1e7fffff),
            );
        }

        let pon_limit_bits = fluxd_pow::difficulty::target_to_compact(&params.pon_limit);
        for height in activation_height..=last_height {
            let hash = test_hash(height as u8);
            let prev_hash = test_hash((height - 1) as u8);
            let time = base_time
                + (activation_height as i64 - 1) * params.pow_target_spacing
                + (height as i64 - activation_height as i64 + 1) * params.pon_target_spacing;

            let bits = if height == activation_height {
                pon_limit_bits
            } else {
                expected_pon_bits(&chainstate, &prev_hash, height, &params, Some(&pending))
                    .expect("expected bits")
            };

            pending.insert(
                hash,
                make_header_entry(prev_hash, height, time as u32, bits),
            );
        }

        let stable_bits = pending
            .get(&test_hash(last_height as u8))
            .expect("stable entry")
            .bits;
        let previous_bits = pending
            .get(&test_hash((last_height - 10) as u8))
            .expect("previous entry")
            .bits;

        let stable_target = fluxd_pow::difficulty::compact_to_u256(stable_bits).expect("stable");
        let previous_target =
            fluxd_pow::difficulty::compact_to_u256(previous_bits).expect("previous");

        let diff = if stable_target > previous_target {
            stable_target - previous_target
        } else {
            previous_target - stable_target
        };
        let max_diff = previous_target / primitive_types::U256::from(100u64);
        assert!(diff <= max_diff);
    }

    #[test]
    fn pow_chainwork_accumulates_block_proof() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut consensus = chain_params(Network::Regtest).consensus;
        let pow_bits = fluxd_pow::difficulty::target_to_compact(&consensus.pow_limit);

        let header0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_000_000,
            bits: pow_bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = header0.hash();
        consensus.hash_genesis_block = hash0;
        consensus.checkpoints = vec![fluxd_consensus::params::Checkpoint {
            height: 0,
            hash: hash0,
        }];

        let header1 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: hash0,
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_000_120,
            bits: pow_bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash1 = header1.hash();

        let mut batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&[header0, header1], &consensus, &mut batch, false)
            .expect("insert headers");
        chainstate.commit_batch(batch).expect("commit headers");

        let entry0 = chainstate
            .header_entry(&hash0)
            .expect("entry0")
            .expect("entry0");
        let entry1 = chainstate
            .header_entry(&hash1)
            .expect("entry1")
            .expect("entry1");

        let work = fluxd_pow::difficulty::block_proof(pow_bits).expect("block proof");
        let expected_0 = work;
        let expected_1 = work + work;

        assert_eq!(entry0.chainwork_value(), expected_0);
        assert_eq!(entry1.chainwork_value(), expected_1);
    }

    #[test]
    fn pon_chainwork_uses_fixed_work() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut consensus = chain_params(Network::Regtest).consensus;
        consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;

        let pow_bits = fluxd_pow::difficulty::target_to_compact(&consensus.pow_limit);
        let pon_bits = fluxd_pow::difficulty::target_to_compact(&consensus.pon_start_limit);

        let header0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_000_000,
            bits: pow_bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = header0.hash();
        consensus.hash_genesis_block = hash0;
        consensus.checkpoints = vec![fluxd_consensus::params::Checkpoint {
            height: 0,
            hash: hash0,
        }];

        let header1 = BlockHeader {
            version: fluxd_primitives::block::PON_VERSION,
            prev_block: hash0,
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_000_001,
            bits: pon_bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [0x11; 32],
                index: 1,
            },
            block_sig: vec![0x01],
        };
        let hash1 = header1.hash();

        let mut batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&[header0, header1], &consensus, &mut batch, false)
            .expect("insert headers");
        chainstate.commit_batch(batch).expect("commit headers");

        let entry0 = chainstate
            .header_entry(&hash0)
            .expect("entry0")
            .expect("entry0");
        let entry1 = chainstate
            .header_entry(&hash1)
            .expect("entry1")
            .expect("entry1");

        let pow_work = fluxd_pow::difficulty::block_proof(pow_bits).expect("block proof");
        let pon_work = primitive_types::U256::from(1u64 << 40);

        assert_eq!(entry0.chainwork_value(), pow_work);
        assert_eq!(entry1.chainwork_value(), pow_work + pon_work);
    }

    #[test]
    fn disconnect_restores_utxo_set_for_intrablock_spends() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let seed_script = vec![0x51];
        let seed_outpoint = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        let seed_entry = UtxoEntry {
            value: 50,
            script_pubkey: seed_script.clone(),
            height: 0,
            is_coinbase: false,
        };
        let mut seed_batch = WriteBatch::new();
        chainstate
            .utxos
            .put(&mut seed_batch, &seed_outpoint, &seed_entry);
        chainstate
            .address_index
            .insert(&mut seed_batch, &seed_entry.script_pubkey, &seed_outpoint);
        chainstate.commit_batch(seed_batch).expect("seed utxo");
        let seed_stats = chainstate.utxo_stats_or_compute().expect("seed stats");
        assert_eq!(
            seed_stats,
            UtxoStats {
                txouts: 1,
                total_amount: seed_entry.value
            }
        );

        let mut params = chain_params(Network::Regtest);
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: current_time_secs() as u32,
            bits: block_bits_from_params(&params.consensus),
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let block_hash = header.hash();
        params.consensus.hash_genesis_block = block_hash;
        params.consensus.checkpoints = vec![fluxd_consensus::params::Checkpoint {
            height: 0,
            hash: block_hash,
        }];

        let mut header_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut header_batch,
                false,
            )
            .expect("insert header");
        chainstate
            .commit_batch(header_batch)
            .expect("commit header");

        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        let tx1 = make_tx(
            vec![TxIn {
                prevout: seed_outpoint.clone(),
                script_sig: Vec::new(),
                sequence: 0,
            }],
            vec![TxOut {
                value: seed_entry.value,
                script_pubkey: vec![0x52],
            }],
        );
        let tx1id = tx1.txid().expect("txid1");
        let outpoint1 = OutPoint {
            hash: tx1id,
            index: 0,
        };

        let tx2 = make_tx(
            vec![TxIn {
                prevout: outpoint1.clone(),
                script_sig: Vec::new(),
                sequence: 0,
            }],
            vec![TxOut {
                value: seed_entry.value,
                script_pubkey: vec![0x53],
            }],
        );
        let tx2id = tx2.txid().expect("txid2");
        let outpoint2 = OutPoint {
            hash: tx2id,
            index: 0,
        };

        let block = Block {
            header,
            transactions: vec![coinbase, tx1.clone(), tx2.clone()],
        };

        let flags = ValidationFlags::default();
        let batch = chainstate
            .connect_block(&block, 0, &params, &flags, true, None, None, None, None)
            .expect("connect block");
        chainstate.commit_batch(batch).expect("commit connect");
        let connected_stats = chainstate.utxo_stats().expect("utxo stats").expect("stats");
        assert_eq!(
            connected_stats,
            UtxoStats {
                txouts: 2,
                total_amount: seed_entry.value
            }
        );

        assert!(!chainstate
            .utxo_exists(&seed_outpoint)
            .expect("seed utxo exists"));
        assert!(!chainstate.utxo_exists(&outpoint1).expect("tx1 utxo exists"));
        assert!(chainstate.utxo_exists(&outpoint2).expect("tx2 utxo exists"));
        assert_eq!(
            chainstate
                .spent_info(&seed_outpoint)
                .expect("spent index query")
                .expect("missing spent entry"),
            SpentIndexValue {
                txid: tx1id,
                input_index: 0,
                block_height: 0,
                details: Some(SpentIndexDetails {
                    satoshis: seed_entry.value,
                    address_type: 0,
                    address_hash: [0u8; 20],
                }),
            }
        );
        assert_eq!(
            chainstate
                .spent_info(&outpoint1)
                .expect("spent index query")
                .expect("missing spent entry"),
            SpentIndexValue {
                txid: tx2id,
                input_index: 0,
                block_height: 0,
                details: Some(SpentIndexDetails {
                    satoshis: seed_entry.value,
                    address_type: 0,
                    address_hash: [0u8; 20],
                }),
            }
        );

        let batch = chainstate
            .disconnect_block(&block_hash)
            .expect("disconnect");
        chainstate.commit_batch(batch).expect("commit disconnect");
        let disconnected_stats = chainstate.utxo_stats().expect("utxo stats").expect("stats");
        assert_eq!(
            disconnected_stats,
            UtxoStats {
                txouts: 1,
                total_amount: seed_entry.value
            }
        );

        assert!(chainstate
            .utxo_exists(&seed_outpoint)
            .expect("seed utxo restored"));
        assert!(!chainstate
            .utxo_exists(&outpoint1)
            .expect("tx1 output removed"));
        assert!(!chainstate
            .utxo_exists(&outpoint2)
            .expect("tx2 output removed"));
        assert!(chainstate
            .spent_info(&seed_outpoint)
            .expect("spent index query")
            .is_none());
        assert!(chainstate
            .spent_info(&outpoint1)
            .expect("spent index query")
            .is_none());

        assert!(chainstate
            .tx_location(&tx1id)
            .expect("tx location query")
            .is_none());
    }

    #[test]
    fn insert_headers_persists_header_bytes() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let mut params = chain_params(Network::Regtest);
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: current_time_secs() as u32,
            bits: block_bits_from_params(&params.consensus),
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash = header.hash();
        params.consensus.hash_genesis_block = hash;
        params.consensus.checkpoints =
            vec![fluxd_consensus::params::Checkpoint { height: 0, hash }];

        let mut batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut batch,
                false,
            )
            .expect("insert header");
        chainstate.commit_batch(batch).expect("commit header");

        let stored = chainstate
            .block_header_bytes(&hash)
            .expect("load header bytes")
            .expect("header bytes missing");
        assert_eq!(stored, header.consensus_encode());
    }

    #[test]
    fn connect_updates_sapling_value_pool() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let seed_script = vec![0x51];
        let seed_outpoint = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        let seed_entry = UtxoEntry {
            value: 50,
            script_pubkey: seed_script.clone(),
            height: 0,
            is_coinbase: false,
        };
        let mut seed_batch = WriteBatch::new();
        chainstate
            .utxos
            .put(&mut seed_batch, &seed_outpoint, &seed_entry);
        chainstate
            .address_index
            .insert(&mut seed_batch, &seed_entry.script_pubkey, &seed_outpoint);
        chainstate.commit_batch(seed_batch).expect("seed utxo");

        let mut params = chain_params(Network::Regtest);
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: current_time_secs() as u32,
            bits: block_bits_from_params(&params.consensus),
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let block_hash = header.hash();
        params.consensus.hash_genesis_block = block_hash;
        params.consensus.checkpoints = vec![fluxd_consensus::params::Checkpoint {
            height: 0,
            hash: block_hash,
        }];

        let mut header_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut header_batch,
                false,
            )
            .expect("insert header");
        chainstate
            .commit_batch(header_batch)
            .expect("commit header");

        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: Vec::new(),
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );

        let sapling_tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: seed_outpoint.clone(),
                script_sig: Vec::new(),
                sequence: 0,
            }],
            vout: vec![TxOut {
                value: 40,
                script_pubkey: vec![0x52],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: -10,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };

        let block = Block {
            header,
            transactions: vec![coinbase, sapling_tx],
        };

        let flags = ValidationFlags::default();
        let batch = chainstate
            .connect_block(&block, 0, &params, &flags, true, None, None, None, None)
            .expect("connect block");
        chainstate.commit_batch(batch).expect("commit connect");

        let utxo_stats = chainstate.utxo_stats().expect("utxo stats").expect("stats");
        assert_eq!(
            utxo_stats,
            UtxoStats {
                txouts: 2,
                total_amount: 40
            }
        );
        let pools = chainstate
            .value_pools()
            .expect("value pools")
            .expect("pools");
        assert_eq!(
            pools,
            ValuePools {
                sprout: 0,
                sapling: 10
            }
        );

        let batch = chainstate
            .disconnect_block(&block_hash)
            .expect("disconnect");
        chainstate.commit_batch(batch).expect("commit disconnect");

        let utxo_stats = chainstate.utxo_stats().expect("utxo stats").expect("stats");
        assert_eq!(
            utxo_stats,
            UtxoStats {
                txouts: 1,
                total_amount: 50
            }
        );
        let pools = chainstate
            .value_pools()
            .expect("value pools")
            .expect("pools");
        assert_eq!(
            pools,
            ValuePools {
                sprout: 0,
                sapling: 0
            }
        );
    }

    #[test]
    fn fluxnode_start_validates_signature_and_collateral_script() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let collateral_secret = make_test_secret_key(1);
        let operator_secret = make_test_secret_key(2);
        let secp = Secp256k1::signing_only();
        let collateral_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &collateral_secret);
        let operator_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &operator_secret);

        let collateral_outpoint = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        let entry = UtxoEntry {
            value: 1_000 * COIN,
            script_pubkey: p2pkh_script_for_pubkey(&collateral_pubkey.serialize()),
            height: 0,
            is_coinbase: false,
        };
        store
            .put(
                Column::Utxo,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &entry.encode(),
            )
            .expect("store utxo");

        let mut tx = Transaction {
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
                collateral: collateral_outpoint.clone(),
                collateral_pubkey: collateral_pubkey.serialize().to_vec(),
                pubkey: operator_pubkey.serialize().to_vec(),
                sig_time: 0,
                sig: Vec::new(),
            }))),
        };

        let txid = tx.txid().expect("txid");
        let message = hash256_to_hex(&txid);
        let digest = signed_message_hash(message.as_bytes());
        let msg = Message::from_digest_slice(&digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&msg, &collateral_secret);
        let sig_bytes = encode_compact(&sig, true);
        if let Some(FluxnodeTx::V5(FluxnodeTxV5::Start(start))) = tx.fluxnode.as_mut() {
            start.sig = sig_bytes.to_vec();
        }

        let params = chain_params(Network::Regtest);
        let mut start_meta = HashMap::new();
        chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                FLUXNODE_MIN_CONFIRMATION_DETERMINISTIC,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new(),
                None,
                &mut start_meta,
            )
            .expect("start tx valid");
    }

    #[test]
    fn fluxnode_start_allows_restart_after_confirm_expiration() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let collateral_secret = make_test_secret_key(1);
        let operator_secret = make_test_secret_key(2);
        let secp = Secp256k1::signing_only();
        let collateral_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &collateral_secret);
        let operator_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &operator_secret);

        let collateral_outpoint = OutPoint {
            hash: [0x44; 32],
            index: 0,
        };
        let entry = UtxoEntry {
            value: 1_000 * COIN,
            script_pubkey: p2pkh_script_for_pubkey(&collateral_pubkey.serialize()),
            height: 0,
            is_coinbase: false,
        };
        store
            .put(
                Column::Utxo,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &entry.encode(),
            )
            .expect("store utxo");

        let record = FluxnodeRecord {
            collateral: collateral_outpoint.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 0,
            confirmed_height: 1,
            last_confirmed_height: 1,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: KeyId([0x11; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        store
            .put(
                Column::Fluxnode,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &record.encode(),
            )
            .expect("store record");

        let mut tx = Transaction {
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
                collateral: collateral_outpoint.clone(),
                collateral_pubkey: collateral_pubkey.serialize().to_vec(),
                pubkey: operator_pubkey.serialize().to_vec(),
                sig_time: 0,
                sig: Vec::new(),
            }))),
        };

        let txid = tx.txid().expect("txid");
        let message = hash256_to_hex(&txid);
        let digest = signed_message_hash(message.as_bytes());
        let msg = Message::from_digest_slice(&digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&msg, &collateral_secret);
        let sig_bytes = encode_compact(&sig, true);
        if let Some(FluxnodeTx::V5(FluxnodeTxV5::Start(start))) = tx.fluxnode.as_mut() {
            start.sig = sig_bytes.to_vec();
        }

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        params.fluxnode.start_payments_height = i64::MAX;

        // Seed parent header at height 60 and connect blocks 61 (not yet expired: 1 < 61-60 is false)
        // and 62 (expired: 1 < 62-60 is true).
        let connect_empty_block_at = |height: i32, prev_hash: Hash256| -> Hash256 {
            let coinbase = make_tx(
                vec![TxIn {
                    prevout: OutPoint::null(),
                    script_sig: vec![0x01, height as u8],
                    sequence: u32::MAX,
                }],
                vec![TxOut {
                    value: 0,
                    script_pubkey: vec![0x51],
                }],
            );
            let header = BlockHeader {
                version: CURRENT_VERSION,
                prev_block: prev_hash,
                merkle_root: [height as u8; 32],
                final_sapling_root: [0u8; 32],
                time: 1_700_000_000 + (height as u32) * 30,
                bits: 0x207fffff,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            let hash = header.hash();
            let mut hbatch = WriteBatch::new();
            chainstate.index.put_header(
                &mut hbatch,
                &hash,
                &HeaderEntry {
                    prev_hash,
                    skip_hash: prev_hash,
                    height,
                    time: header.time,
                    bits: header.bits,
                    chainwork: [0u8; 32],
                    status: status_with_header(0),
                },
            );
            chainstate.commit_batch(hbatch).expect("commit header");
            let block = Block {
                header,
                transactions: vec![coinbase],
            };
            let batch = chainstate
                .connect_block(
                    &block,
                    height,
                    &params,
                    &ValidationFlags::default(),
                    true,
                    None,
                    None,
                    None,
                    None,
                )
                .expect("connect block");
            chainstate.commit_batch(batch).expect("commit block");
            hash
        };

        let prev60 = [0x90; 32];
        let mut init_batch = WriteBatch::new();
        chainstate.index.put_header(
            &mut init_batch,
            &prev60,
            &HeaderEntry {
                prev_hash: [0u8; 32],
                skip_hash: [0u8; 32],
                height: 60,
                time: 1_700_000_000,
                bits: 0x207fffff,
                chainwork: [0u8; 32],
                status: status_with_block(status_with_header(0)),
            },
        );
        init_batch.put(
            Column::Meta,
            VALUE_POOLS_KEY,
            ValuePools::default().encode(),
        );
        chainstate
            .index
            .set_height_hash(&mut init_batch, 60, &prev60);
        chainstate.index.set_best_block(&mut init_batch, &prev60);
        chainstate.commit_batch(init_batch).expect("seed tip 60");

        let mut start_meta = HashMap::new();
        // Height 61: 61 - 60 = 1, last_confirmed=1 is NOT < 1 => still Confirmed, restart rejected.
        let hash61 = connect_empty_block_at(61, prev60);
        assert!(chainstate
            .fluxnode_record(&collateral_outpoint)
            .expect("record")
            .is_some());
        assert!(chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                FLUXNODE_MIN_CONFIRMATION_DETERMINISTIC,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new(),
                None,
                &mut start_meta,
            )
            .is_err());

        // Height 62: 62 - 60 = 2, last_confirmed=1 < 2 => expired and deleted, restart allowed.
        let hash62 = connect_empty_block_at(62, hash61);
        assert!(chainstate
            .fluxnode_record(&collateral_outpoint)
            .expect("record")
            .is_none());
        chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                FLUXNODE_MIN_CONFIRMATION_DETERMINISTIC,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new(),
                None,
                &mut start_meta,
            )
            .expect("start tx valid after confirm expiration");

        // Disconnect height 62: confirmed record must be restored cleanly!
        let undo_batch = chainstate.disconnect_block(&hash62).expect("disconnect 62");
        chainstate
            .commit_batch(undo_batch)
            .expect("commit disconnect 62");
        assert_eq!(
            chainstate
                .fluxnode_record(&collateral_outpoint)
                .expect("restored record")
                .expect("must exist")
                .status,
            FluxnodeStatus::Confirmed
        );
    }

    #[test]
    fn fluxnode_start_rejects_restart_when_still_confirmed() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let collateral_secret = make_test_secret_key(1);
        let operator_secret = make_test_secret_key(2);
        let secp = Secp256k1::signing_only();
        let collateral_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &collateral_secret);
        let operator_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &operator_secret);

        let collateral_outpoint = OutPoint {
            hash: [0x55; 32],
            index: 0,
        };
        let entry = UtxoEntry {
            value: 1_000 * COIN,
            script_pubkey: p2pkh_script_for_pubkey(&collateral_pubkey.serialize()),
            height: 0,
            is_coinbase: false,
        };
        store
            .put(
                Column::Utxo,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &entry.encode(),
            )
            .expect("store utxo");

        let record = FluxnodeRecord {
            collateral: collateral_outpoint.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 0,
            confirmed_height: 80,
            last_confirmed_height: 80,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: KeyId([0x11; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        store
            .put(
                Column::Fluxnode,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &record.encode(),
            )
            .expect("store record");

        let mut tx = Transaction {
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
                collateral: collateral_outpoint.clone(),
                collateral_pubkey: collateral_pubkey.serialize().to_vec(),
                pubkey: operator_pubkey.serialize().to_vec(),
                sig_time: 0,
                sig: Vec::new(),
            }))),
        };

        let txid = tx.txid().expect("txid");
        let message = hash256_to_hex(&txid);
        let digest = signed_message_hash(message.as_bytes());
        let msg = Message::from_digest_slice(&digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&msg, &collateral_secret);
        let sig_bytes = encode_compact(&sig, true);
        if let Some(FluxnodeTx::V5(FluxnodeTxV5::Start(start))) = tx.fluxnode.as_mut() {
            start.sig = sig_bytes.to_vec();
        }

        let params = chain_params(Network::Regtest);
        let mut start_meta = HashMap::new();
        let err = chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                FLUXNODE_MIN_CONFIRMATION_DETERMINISTIC,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new(),
                None,
                &mut start_meta,
            )
            .expect_err("start tx rejected while confirmed");
        match err {
            ChainStateError::Validation(ValidationError::Fluxnode(message)) => {
                assert_eq!(message, "fluxnode start collateral already registered");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn fluxnode_start_allows_restart_after_pre_pon_dos_removal() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let collateral_secret = make_test_secret_key(1);
        let operator_secret = make_test_secret_key(2);
        let secp = Secp256k1::signing_only();
        let collateral_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &collateral_secret);
        let operator_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &operator_secret);

        let collateral_outpoint = OutPoint {
            hash: [0x66; 32],
            index: 0,
        };
        let entry = UtxoEntry {
            value: 1_000 * COIN,
            script_pubkey: p2pkh_script_for_pubkey(&collateral_pubkey.serialize()),
            height: 2_019_000,
            is_coinbase: false,
        };
        store
            .put(
                Column::Utxo,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &entry.encode(),
            )
            .expect("store utxo");

        let start_height = 2_019_752u32;
        let op_key_id = fluxd_fluxnode::storage::dedupe_key(&operator_pubkey.serialize());
        let record = FluxnodeRecord {
            collateral: collateral_outpoint.clone(),
            status: FluxnodeStatus::Started,
            tier: 1,
            start_height,
            confirmed_height: 0,
            last_confirmed_height: 0,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: op_key_id,
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        let mut seed = WriteBatch::new();
        seed.put(
            Column::FluxnodeKey,
            op_key_id.0,
            operator_pubkey.serialize().as_slice(),
        );
        seed.put(
            Column::Fluxnode,
            outpoint_key_bytes(&collateral_outpoint).as_bytes(),
            record.encode(),
        );
        chainstate.commit_batch(seed).expect("store started record");

        let mut tx = Transaction {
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
                collateral: collateral_outpoint.clone(),
                collateral_pubkey: collateral_pubkey.serialize().to_vec(),
                pubkey: operator_pubkey.serialize().to_vec(),
                sig_time: 0,
                sig: Vec::new(),
            }))),
        };

        let txid = tx.txid().expect("txid");
        let message = hash256_to_hex(&txid);
        let digest = signed_message_hash(message.as_bytes());
        let msg = Message::from_digest_slice(&digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&msg, &collateral_secret);
        let sig_bytes = encode_compact(&sig, true);
        if let Some(FluxnodeTx::V5(FluxnodeTxV5::Start(start))) = tx.fluxnode.as_mut() {
            start.sig = sig_bytes.to_vec();
        }

        let mut params = chain_params(Network::Mainnet);
        params.consensus.checkpoints.clear();
        params.fluxnode.start_payments_height = i64::MAX;

        let connect_at = |height: i32, prev_hash: Hash256| -> Hash256 {
            let coinbase = make_tx(
                vec![TxIn {
                    prevout: OutPoint::null(),
                    script_sig: vec![0x01, (height & 0xff) as u8],
                    sequence: u32::MAX,
                }],
                vec![TxOut {
                    value: 0,
                    script_pubkey: vec![0x51],
                }],
            );
            let header = BlockHeader {
                version: CURRENT_VERSION,
                prev_block: prev_hash,
                merkle_root: [(height & 0xff) as u8; 32],
                final_sapling_root: sapling_empty_root_hash(),
                time: 1_700_000_000 + (height as u32),
                bits: 0x207fffff,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            let hash = header.hash();
            let mut hbatch = WriteBatch::new();
            chainstate.index.put_header(
                &mut hbatch,
                &hash,
                &HeaderEntry {
                    prev_hash,
                    skip_hash: prev_hash,
                    height,
                    time: header.time,
                    bits: header.bits,
                    chainwork: [0u8; 32],
                    status: status_with_header(0),
                },
            );
            chainstate.commit_batch(hbatch).expect("commit header");
            let block = Block {
                header,
                transactions: vec![coinbase],
            };
            let batch = chainstate
                .connect_block(
                    &block,
                    height,
                    &params,
                    &ValidationFlags::default(),
                    true,
                    None,
                    None,
                    None,
                    None,
                )
                .expect("connect");
            chainstate.commit_batch(batch).expect("commit");
            hash
        };

        // Pre-PON: Started expires to DosProtection at start_height + 60 = 2_019_812,
        // and DosProtection is deleted at start_height + 180 = 2_019_932.
        let prev = [0x91; 32];
        let mut tip_batch = WriteBatch::new();
        chainstate.index.put_header(
            &mut tip_batch,
            &prev,
            &HeaderEntry {
                prev_hash: [0u8; 32],
                skip_hash: [0u8; 32],
                height: 2_019_811,
                time: 1_700_000_000,
                bits: 0x207fffff,
                chainwork: [0u8; 32],
                status: status_with_block(status_with_header(0)),
            },
        );
        tip_batch.put(
            Column::Meta,
            VALUE_POOLS_KEY,
            ValuePools::default().encode(),
        );
        chainstate
            .index
            .set_height_hash(&mut tip_batch, 2_019_811, &prev);
        chainstate.index.set_best_block(&mut tip_batch, &prev);
        chainstate.commit_batch(tip_batch).expect("seed tip");

        // PON signer is valid while Started.
        assert!(chainstate
            .operator_pubkey_bytes(&collateral_outpoint)
            .expect("op key")
            .is_some());

        let hash_dos = connect_at(2_019_812, prev);
        assert_eq!(
            chainstate
                .fluxnode_record(&collateral_outpoint)
                .expect("dos record")
                .expect("present")
                .status,
            FluxnodeStatus::DosProtection
        );
        // PON signer MUST remain valid while in DosProtection (C++ GetFluxnodeData).
        assert!(chainstate
            .operator_pubkey_bytes(&collateral_outpoint)
            .expect("op key in dos")
            .is_some());
        // Restart MUST be rejected while in DosProtection.
        let mut start_meta = HashMap::new();
        assert!(chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                2_019_850,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new(),
                None,
                &mut start_meta,
            )
            .is_err());

        // Move tip to 2_019_931 and connect 2_019_932 (start_height + 180, pre-PON) -> deleted!
        let prev2 = [0x92; 32];
        let mut tip2 = WriteBatch::new();
        chainstate.index.put_header(
            &mut tip2,
            &prev2,
            &HeaderEntry {
                prev_hash: hash_dos,
                skip_hash: hash_dos,
                height: 2_019_931,
                time: 1_700_000_000,
                bits: 0x207fffff,
                chainwork: [0u8; 32],
                status: status_with_block(status_with_header(0)),
            },
        );
        chainstate
            .index
            .set_height_hash(&mut tip2, 2_019_931, &prev2);
        chainstate.index.set_best_block(&mut tip2, &prev2);
        chainstate.commit_batch(tip2).expect("seed tip2");

        let hash_unban = connect_at(2_019_932, prev2);
        assert!(chainstate
            .fluxnode_record(&collateral_outpoint)
            .expect("deleted record")
            .is_none());
        // PON signer must be rejected once expired & deleted.
        assert!(chainstate
            .operator_pubkey_bytes(&collateral_outpoint)
            .expect("op key deleted")
            .is_none());
        // Restart is now allowed!
        chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                2_020_002,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &HashMap::new(),
                None,
                &mut start_meta,
            )
            .expect("start tx valid after pre-PON DoS removal");

        // Disconnect 2_019_932 must restore DosProtection!
        let undo_unban = chainstate
            .disconnect_block(&hash_unban)
            .expect("disconnect unban");
        chainstate
            .commit_batch(undo_unban)
            .expect("commit disconnect unban");
        assert_eq!(
            chainstate
                .fluxnode_record(&collateral_outpoint)
                .expect("restored dos")
                .expect("present")
                .status,
            FluxnodeStatus::DosProtection
        );
    }

    #[test]
    fn fluxnode_confirm_validates_operator_and_benchmark_signatures() {
        const BENCH_KEYS: [TimedPublicKey; 1] = [TimedPublicKey {
            key: "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            valid_from: 0,
        }];

        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let operator_secret = make_test_secret_key(2);
        let benchmark_secret = make_test_secret_key(1);
        let secp = Secp256k1::signing_only();
        let operator_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &operator_secret);

        let collateral_outpoint = OutPoint {
            hash: [0x22; 32],
            index: 5,
        };

        let record = FluxnodeRecord {
            collateral: collateral_outpoint.clone(),
            status: FluxnodeStatus::Started,
            tier: 1,
            start_height: 0,
            confirmed_height: 0,
            last_confirmed_height: 0,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: KeyId([0x11; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        store
            .put(
                Column::Utxo,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &UtxoEntry {
                    value: 1_000 * COIN,
                    script_pubkey: vec![0x51],
                    height: 0,
                    is_coinbase: false,
                }
                .encode(),
            )
            .expect("store collateral utxo");

        store
            .put(
                Column::Fluxnode,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &record.encode(),
            )
            .expect("store record");

        let mut params = chain_params(Network::Regtest);
        params.fluxnode.benchmarking_public_keys = &BENCH_KEYS;

        let mut tx = Transaction {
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
            fluxnode: Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(FluxnodeConfirmTx {
                collateral: collateral_outpoint.clone(),
                sig_time: 1,
                benchmark_tier: 1,
                benchmark_sig_time: 1,
                update_type: 0,
                ip: "127.0.0.1".to_string(),
                ip_raw: None,
                sig: Vec::new(),
                benchmark_sig: Vec::new(),
            }))),
        };

        let confirm = match tx.fluxnode.as_mut() {
            Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm))) => confirm,
            _ => panic!("missing confirm"),
        };
        let operator_msg = fluxnode_confirm_message(confirm);
        let operator_digest = signed_message_hash(&operator_msg);
        let operator_msg = Message::from_digest_slice(&operator_digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&operator_msg, &operator_secret);
        confirm.sig = encode_compact(&sig, true).to_vec();

        let benchmark_msg = fluxnode_benchmark_message(confirm);
        let benchmark_digest = signed_message_hash(&benchmark_msg);
        let benchmark_msg = Message::from_digest_slice(&benchmark_digest).expect("msg");
        let sig = secp.sign_ecdsa_recoverable(&benchmark_msg, &benchmark_secret);
        confirm.benchmark_sig = encode_compact(&sig, true).to_vec();

        let txid = tx.txid().expect("txid");
        let mut operator_pubkeys = HashMap::new();
        operator_pubkeys.insert(
            collateral_outpoint.clone(),
            operator_pubkey.serialize().to_vec(),
        );
        let mut start_meta = HashMap::new();
        chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                100,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect("confirm valid");

        // Intra-block spent collateral must reject CONFIRM (P0-5 / CheckFluxnodeTxInput).
        let mut spent = HashSet::new();
        spent.insert(outpoint_key_bytes(&collateral_outpoint));
        let err = chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                100,
                &params,
                &HashMap::new(),
                &spent,
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect_err("spent collateral must reject confirm");
        assert!(matches!(
            err,
            ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode collateral spent in block"
            ))
        ));

        // Immature collateral (< 100 confs) must reject CONFIRM.
        let err = chainstate
            .validate_fluxnode_tx(
                &tx,
                &txid,
                99,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect_err("immature collateral must reject confirm");
        assert!(matches!(
            err,
            ChainStateError::Validation(ValidationError::Fluxnode("fluxnode collateral too new"))
        ));
    }

    #[test]
    fn fluxnode_confirm_enforces_tier_status_and_update_interval_rules() {
        const BENCH_KEYS: [TimedPublicKey; 1] = [TimedPublicKey {
            key: "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            valid_from: 0,
        }];

        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let operator_secret = make_test_secret_key(2);
        let benchmark_secret = make_test_secret_key(1);
        let secp = Secp256k1::signing_only();
        let operator_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &operator_secret);
        let collateral_outpoint = OutPoint {
            hash: [0x77; 32],
            index: 0,
        };
        store
            .put(
                Column::Utxo,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &UtxoEntry {
                    value: 40_000 * COIN,
                    script_pubkey: vec![0x51],
                    height: 0,
                    is_coinbase: false,
                }
                .encode(),
            )
            .expect("store collateral utxo");

        let mut params = chain_params(Network::Regtest);
        params.fluxnode.benchmarking_public_keys = &BENCH_KEYS;
        let mut operator_pubkeys = HashMap::new();
        operator_pubkeys.insert(
            collateral_outpoint.clone(),
            operator_pubkey.serialize().to_vec(),
        );

        let sign_confirm =
            |benchmark_tier: u8, update_type: u8, ip: &str| -> (Transaction, Hash256) {
                let mut tx = Transaction {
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
                    fluxnode: Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(FluxnodeConfirmTx {
                        collateral: collateral_outpoint.clone(),
                        sig_time: 10,
                        benchmark_tier,
                        benchmark_sig_time: 10,
                        update_type,
                        ip: ip.to_string(),
                        ip_raw: None,
                        sig: Vec::new(),
                        benchmark_sig: Vec::new(),
                    }))),
                };
                let confirm = match tx.fluxnode.as_mut() {
                    Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm))) => confirm,
                    _ => unreachable!(),
                };
                let op_msg = fluxnode_confirm_message(confirm);
                let op_sig = secp.sign_ecdsa_recoverable(
                    &Message::from_digest_slice(&signed_message_hash(&op_msg)).unwrap(),
                    &operator_secret,
                );
                confirm.sig = encode_compact(&op_sig, true).to_vec();
                let b_msg = fluxnode_benchmark_message(confirm);
                let b_sig = secp.sign_ecdsa_recoverable(
                    &Message::from_digest_slice(&signed_message_hash(&b_msg)).unwrap(),
                    &benchmark_secret,
                );
                confirm.benchmark_sig = encode_compact(&b_sig, true).to_vec();
                let txid = tx.txid().unwrap();
                (tx, txid)
            };

        // 1) Benchmark tier lower than collateral tier (Stratus=3 vs Cumulus=1) must fail.
        let started_stratus = FluxnodeRecord {
            collateral: collateral_outpoint.clone(),
            status: FluxnodeStatus::Started,
            tier: 3,
            start_height: 100,
            confirmed_height: 0,
            last_confirmed_height: 0,
            last_paid_height: 0,
            collateral_value: 40_000 * COIN,
            operator_pubkey: KeyId([0x11; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        store
            .put(
                Column::Fluxnode,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &started_stratus.encode(),
            )
            .expect("store started");
        let (low_bench_tx, low_bench_txid) = sign_confirm(1, 0, "1.2.3.4");
        let mut start_meta = HashMap::new();
        let err = chainstate
            .validate_fluxnode_tx(
                &low_bench_tx,
                &low_bench_txid,
                110,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect_err("benchmark tier below collateral tier must fail");
        assert!(matches!(
            err,
            ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode confirm benchmark tier too low for collateral"
            ))
        ));

        // 2) INITIAL_CONFIRM must fail when node is in DosProtection state.
        let mut dos_record = started_stratus.clone();
        dos_record.status = FluxnodeStatus::DosProtection;
        store
            .put(
                Column::Fluxnode,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &dos_record.encode(),
            )
            .expect("store dos");
        let (init_tx, init_txid) = sign_confirm(3, 0, "1.2.3.4");
        let err = chainstate
            .validate_fluxnode_tx(
                &init_tx,
                &init_txid,
                170,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect_err("initial confirm in DoS state must fail");
        assert!(matches!(
            err,
            ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode initial confirm requires started status"
            ))
        ));

        // 3) UPDATE_CONFIRM enforces CheckConfirmationHeights + IP change shortcut.
        let mut confirmed_record = started_stratus;
        confirmed_record.status = FluxnodeStatus::Confirmed;
        confirmed_record.confirmed_height = 200;
        confirmed_record.last_confirmed_height = 200;
        confirmed_record.ip = "1.2.3.4".to_string();
        store
            .put(
                Column::Fluxnode,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &confirmed_record.encode(),
            )
            .expect("store confirmed");

        // Same IP at distance 40 (<= V1 min 40, regtest upgrades) must fail.
        let (same_ip_tx, same_ip_txid) = sign_confirm(3, 1, "1.2.3.4");
        let err = chainstate
            .validate_fluxnode_tx(
                &same_ip_tx,
                &same_ip_txid,
                240,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect_err("same-IP update confirm at min distance must fail");
        assert!(matches!(
            err,
            ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode update confirm too soon"
            ))
        ));

        // Different IP at distance 4 (< 5) still fails, distance 5 (>= 5) after Flux upgrade passes.
        params.consensus.upgrades[UpgradeIndex::Flux as usize].activation_height = 1;
        let (new_ip_tx, new_ip_txid) = sign_confirm(3, 1, "5.6.7.8");
        assert!(chainstate
            .validate_fluxnode_tx(
                &new_ip_tx,
                &new_ip_txid,
                204,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .is_err());
        chainstate
            .validate_fluxnode_tx(
                &new_ip_tx,
                &new_ip_txid,
                205,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect("IP-change update confirm at distance 5 passes after Flux upgrade");
    }

    #[test]
    fn fluxnode_update_confirm_non_utf8_ip_raw_byte_parity() {
        const BENCH_KEYS: [TimedPublicKey; 1] = [TimedPublicKey {
            key: "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            valid_from: 0,
        }];

        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);

        let operator_secret = make_test_secret_key(2);
        let benchmark_secret = make_test_secret_key(1);
        let secp = Secp256k1::signing_only();
        let operator_pubkey = secp256k1::PublicKey::from_secret_key(&secp, &operator_secret);
        let collateral_outpoint = OutPoint {
            hash: [0x78; 32],
            index: 0,
        };
        store
            .put(
                Column::Utxo,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &UtxoEntry {
                    value: 40_000 * COIN,
                    script_pubkey: vec![0x51],
                    height: 0,
                    is_coinbase: false,
                }
                .encode(),
            )
            .expect("store collateral utxo");

        let mut params = chain_params(Network::Regtest);
        params.fluxnode.benchmarking_public_keys = &BENCH_KEYS;
        params.consensus.upgrades[UpgradeIndex::Flux as usize].activation_height = 1;
        let mut operator_pubkeys = HashMap::new();
        operator_pubkeys.insert(
            collateral_outpoint.clone(),
            operator_pubkey.serialize().to_vec(),
        );

        let sign_confirm_raw = |update_type: u8, raw_ip: &[u8]| -> (Transaction, Hash256) {
            let (ip, ip_raw) = match std::str::from_utf8(raw_ip) {
                Ok(valid) => (valid.to_string(), None),
                Err(_) => (
                    String::from_utf8_lossy(raw_ip).into_owned(),
                    Some(raw_ip.to_vec()),
                ),
            };
            let mut tx = Transaction {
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
                fluxnode: Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(FluxnodeConfirmTx {
                    collateral: collateral_outpoint.clone(),
                    sig_time: 10,
                    benchmark_tier: 3,
                    benchmark_sig_time: 10,
                    update_type,
                    ip,
                    ip_raw,
                    sig: Vec::new(),
                    benchmark_sig: Vec::new(),
                }))),
            };
            let confirm = match tx.fluxnode.as_mut() {
                Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm))) => confirm,
                _ => unreachable!(),
            };
            let op_msg = fluxnode_confirm_message(confirm);
            let op_sig = secp.sign_ecdsa_recoverable(
                &Message::from_digest_slice(&signed_message_hash(&op_msg)).unwrap(),
                &operator_secret,
            );
            confirm.sig = encode_compact(&op_sig, true).to_vec();
            let b_msg = fluxnode_benchmark_message(confirm);
            let b_sig = secp.sign_ecdsa_recoverable(
                &Message::from_digest_slice(&signed_message_hash(&b_msg)).unwrap(),
                &benchmark_secret,
            );
            confirm.benchmark_sig = encode_compact(&b_sig, true).to_vec();
            let txid = tx.txid().unwrap();
            (tx, txid)
        };

        // Seed a Started record, then apply INITIAL_CONFIRM with non-UTF-8 raw IP `R = b"1.2.3.4:\xff"`
        // through `apply_fluxnode_tx` so raw IP storage, encode, and decode are exercised end-to-end.
        let started = FluxnodeRecord {
            collateral: collateral_outpoint.clone(),
            status: FluxnodeStatus::Started,
            tier: 3,
            start_height: 100,
            confirmed_height: 0,
            last_confirmed_height: 0,
            last_paid_height: 0,
            collateral_value: 40_000 * COIN,
            operator_pubkey: KeyId([0x11; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        store
            .put(
                Column::Fluxnode,
                outpoint_key_bytes(&collateral_outpoint).as_bytes(),
                &started.encode(),
            )
            .expect("store started");

        let raw_ip = b"1.2.3.4:\xff";
        let lossy_ip = "1.2.3.4:\u{FFFD}";
        let (init_tx, _) = sign_confirm_raw(0, raw_ip);
        let mut init_batch = WriteBatch::new();
        apply_fluxnode_tx(store.as_ref(), &mut init_batch, &init_tx, 200, None)
            .expect("apply initial confirm with raw ip");
        chainstate
            .commit_batch(init_batch)
            .expect("commit initial confirm");

        let stored = chainstate
            .fluxnode_record(&collateral_outpoint)
            .expect("load record")
            .expect("record present");
        assert_eq!(stored.ip_bytes(), raw_ip.as_slice());
        assert_eq!(stored.ip_raw.as_deref(), Some(raw_ip.as_slice()));
        assert_eq!(stored.ip, lossy_ip);

        // (a) UPDATE_CONFIRM at distance 10 blocks with the SAME raw IP `R` must be REJECTED
        //     as too soon (not an IP change).
        let (same_raw_tx, same_raw_txid) = sign_confirm_raw(1, raw_ip);
        let mut start_meta = HashMap::new();
        let err = chainstate
            .validate_fluxnode_tx(
                &same_raw_tx,
                &same_raw_txid,
                210,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect_err("same non-UTF-8 raw IP at distance 10 must be rejected");
        assert!(matches!(
            err,
            ChainStateError::Validation(ValidationError::Fluxnode(
                "fluxnode update confirm too soon"
            ))
        ));

        // (b) UPDATE_CONFIRM at distance 10 blocks with the lossy UTF-8 string `L` has distinct
        //     wire bytes (`0xef 0xbf 0xbd` != `0xff`), so it is an IP change and must be ACCEPTED.
        let (lossy_tx, lossy_txid) = sign_confirm_raw(1, lossy_ip.as_bytes());
        chainstate
            .validate_fluxnode_tx(
                &lossy_tx,
                &lossy_txid,
                210,
                &params,
                &HashMap::new(),
                &HashSet::new(),
                &operator_pubkeys,
                None,
                &mut start_meta,
            )
            .expect("lossy UTF-8 string differs from raw non-UTF-8 bytes and passes as IP change");
    }

    #[test]
    fn duplicate_pon_header_does_not_overwrite_stored_header() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 1024 * 1024).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 1024 * 1024).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let genesis_header = fluxd_primitives::block::BlockHeader {
            version: 4,
            prev_block: [0u8; 32],
            merkle_root: [0x01; 32],
            final_sapling_root: [0u8; 32],
            time: params.consensus.genesis_time as u32,
            bits: 0x207fffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let genesis_hash = genesis_header.hash();
        params.consensus.hash_genesis_block = genesis_hash;
        params.consensus.checkpoints.clear();
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;

        let mut batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis_header),
                &params.consensus,
                &mut batch,
                false,
            )
            .expect("insert genesis");
        store.write_batch(&batch).expect("commit genesis");

        let original_sig = vec![0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01];
        let header1 = fluxd_primitives::block::BlockHeader {
            version: fluxd_primitives::block::PON_VERSION,
            prev_block: genesis_hash,
            merkle_root: [0x11; 32],
            final_sapling_root: [0u8; 32],
            time: genesis_header.time + 30,
            bits: 0x207fffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [0x22; 32],
                index: 0,
            },
            block_sig: original_sig.clone(),
        };
        let hash = header1.hash();
        let mut batch1 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header1),
                &params.consensus,
                &mut batch1,
                false,
            )
            .expect("insert pon header");
        store.write_batch(&batch1).expect("commit pon header");

        // Same header hash with tampered block_sig must NOT overwrite stored BlockHeader.
        let mut header2 = header1;
        header2.block_sig = vec![0xde, 0xad, 0xbe, 0xef];
        assert_eq!(header2.hash(), hash);
        let mut batch2 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&[header2], &params.consensus, &mut batch2, false)
            .expect("duplicate header");
        store.write_batch(&batch2).expect("commit duplicate");

        let stored_raw = store
            .get(Column::BlockHeader, &hash)
            .expect("get header")
            .expect("header present");
        let decoded =
            fluxd_primitives::block::BlockHeader::consensus_decode(&stored_raw).expect("decode");
        assert_eq!(decoded.block_sig, original_sig);
    }

    #[test]
    fn non_poisoning_error_classification_matches_cpp() {
        let sig_err = ChainStateError::from(pon_validation::PonError::SignatureFailure(
            "pon signature verification failed",
        ));
        assert!(sig_err.is_non_poisoning_block_error());

        let merkle_err = ChainStateError::from(ValidationError::MerkleMismatch);
        assert!(merkle_err.is_non_poisoning_block_error());

        let dup_tx_err = ChainStateError::from(ValidationError::DuplicateTransaction);
        assert!(dup_tx_err.is_non_poisoning_block_error());

        let block_size_err =
            ChainStateError::from(ValidationError::InvalidBlock("block size too large"));
        assert!(block_size_err.is_non_poisoning_block_error());

        let block_tx_count_err = ChainStateError::from(ValidationError::InvalidBlock(
            "block transaction count too large",
        ));
        assert!(block_tx_count_err.is_non_poisoning_block_error());

        let block_empty_err = ChainStateError::from(ValidationError::InvalidBlock(
            "block must contain at least one transaction",
        ));
        assert!(
            !block_empty_err.is_non_poisoning_block_error(),
            "reachable only for hash-committed all-zero merkle root; stripped 0-tx blocks hit MerkleMismatch first"
        );

        let tx_size_err =
            ChainStateError::from(ValidationError::InvalidTransaction("transaction too large"));
        assert!(tx_size_err.is_non_poisoning_block_error());

        let confirm_missing_sig_err = ChainStateError::from(ValidationError::Fluxnode(
            "fluxnode confirm missing signatures",
        ));
        assert!(confirm_missing_sig_err.is_non_poisoning_block_error());

        let hdr_err = ChainStateError::from(pon_validation::PonError::InvalidHeader(
            "pon hash does not meet target",
        ));
        assert!(!hdr_err.is_non_poisoning_block_error());

        let coinbase_err =
            ChainStateError::from(ValidationError::InvalidBlock("coinbase height mismatch"));
        assert!(!coinbase_err.is_non_poisoning_block_error());
    }

    #[test]
    fn connect_block_stripped_zero_tx_block_is_non_poisoning_and_allows_genuine_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 100_000;

        let cb0 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: block_subsidy(0, &params.consensus),
                script_pubkey: vec![0x51],
            }],
        );
        let txid0 = cb0.txid().expect("txid0");
        let genesis = Block {
            header: BlockHeader {
                version: CURRENT_VERSION,
                prev_block: [0u8; 32],
                merkle_root: txid0,
                final_sapling_root: [0u8; 32],
                time: params.consensus.genesis_time,
                bits: 0x207f_ffff,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb0],
        };
        let hash0 = genesis.header.hash();
        params.consensus.hash_genesis_block = hash0;

        let cb1 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x51, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: block_subsidy(1, &params.consensus),
                script_pubkey: vec![0x52],
            }],
        );
        let txid1 = cb1.txid().expect("txid1");
        let time1 = genesis.header.time + 150;
        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate
            .commit_batch(hdr_batch)
            .expect("commit genesis header");

        let flags = ValidationFlags::default();
        let b0 = chainstate
            .connect_block(&genesis, 0, &params, &flags, false, None, None, None, None)
            .expect("connect genesis");
        chainstate.commit_batch(b0).expect("commit genesis");

        let bits1 = chainstate
            .next_work_required_bits(&hash0, 1, time1 as i64, &params.consensus)
            .expect("bits1");
        let block1 = Block {
            header: BlockHeader {
                version: CURRENT_VERSION,
                prev_block: hash0,
                merkle_root: txid1,
                final_sapling_root: [0u8; 32],
                time: time1,
                bits: bits1,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb1],
        };
        let hash1 = block1.header.hash();
        let mut hdr1_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&block1.header),
                &params.consensus,
                &mut hdr1_batch,
                false,
            )
            .expect("insert block1 header");
        chainstate
            .commit_batch(hdr1_batch)
            .expect("commit block1 header");

        // Stripped 0-tx block must fail with non-poisoning MerkleMismatch.
        let stripped_block1 = Block {
            header: block1.header.clone(),
            transactions: Vec::new(),
        };
        let err = chainstate
            .connect_block(
                &stripped_block1,
                1,
                &params,
                &flags,
                false,
                None,
                None,
                None,
                None,
            )
            .expect_err("stripped 0-tx block must be rejected");
        assert!(
            matches!(
                err,
                ChainStateError::Validation(ValidationError::MerkleMismatch)
            ),
            "expected MerkleMismatch for stripped 0-tx block, got {err:?}"
        );
        assert!(err.is_non_poisoning_block_error());

        // Connecting the genuine block immediately afterward must succeed.
        let b1 = chainstate
            .connect_block(&block1, 1, &params, &flags, false, None, None, None, None)
            .expect("genuine block1 must connect after stripped attempt");
        chainstate.commit_batch(b1).expect("commit block1");
        let tip = chainstate.best_block().expect("tip").expect("tip present");
        assert_eq!(tip.height, 1);
        assert_eq!(tip.hash, hash1);
    }

    #[test]
    fn reconsider_block_clears_failed_flag_on_target_and_descendants() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();

        let h0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        params.consensus.hash_genesis_block = hash0;

        let h1 = BlockHeader {
            prev_block: hash0,
            time: h0.time + 150,
            merkle_root: [1u8; 32],
            ..h0.clone()
        };
        let hash1 = h1.hash();

        let h2 = BlockHeader {
            prev_block: hash1,
            time: h1.time + 150,
            merkle_root: [2u8; 32],
            ..h0.clone()
        };
        let hash2 = h2.hash();

        let h_fork = BlockHeader {
            prev_block: hash0,
            time: h0.time + 151,
            merkle_root: [3u8; 32],
            ..h0.clone()
        };
        let hash_fork = h_fork.hash();

        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[h0, h1, h2, h_fork],
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert headers");
        chainstate.commit_batch(hdr_batch).expect("commit headers");

        // Mark h1, its child h2, and an unrelated sibling fork h_fork as failed.
        let mut fail_batch = WriteBatch::new();
        chainstate
            .mark_header_failed(&mut fail_batch, &hash1)
            .expect("mark h1 failed");
        chainstate
            .mark_header_failed(&mut fail_batch, &hash2)
            .expect("mark h2 failed");
        chainstate
            .mark_header_failed(&mut fail_batch, &hash_fork)
            .expect("mark fork failed");
        chainstate
            .commit_batch(fail_batch)
            .expect("commit failures");

        assert!(chainstate
            .header_entry(&hash1)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(chainstate
            .header_entry(&hash2)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(chainstate
            .header_entry(&hash_fork)
            .unwrap()
            .unwrap()
            .is_failed());

        // Unknown header returns Ok(false).
        assert!(!chainstate.reconsider_block(&[0xee; 32]).unwrap());

        // Reconsidering h1 clears h1 and its descendant h2 while preserving unrelated h_fork.
        assert!(chainstate.reconsider_block(&hash1).unwrap());
        assert!(!chainstate
            .header_entry(&hash1)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(!chainstate
            .header_entry(&hash2)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(chainstate
            .header_entry(&hash_fork)
            .unwrap()
            .unwrap()
            .is_failed());

        // Second call is a clean idempotent no-op.
        assert!(!chainstate.reconsider_block(&hash1).unwrap());

        // Verify persisted store (bypassing header cache) also reflects cleared flags.
        assert!(!chainstate
            .index
            .get_header(&hash1)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(!chainstate
            .index
            .get_header(&hash2)
            .unwrap()
            .unwrap()
            .is_failed());
    }

    #[test]
    fn reconsider_block_descendant_clears_failed_ancestors_and_promotes_best_header() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();

        let h0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        params.consensus.hash_genesis_block = hash0;

        let h1 = BlockHeader {
            prev_block: hash0,
            time: h0.time + 150,
            merkle_root: [1u8; 32],
            ..h0.clone()
        };
        let hash1 = h1.hash();

        let h2 = BlockHeader {
            prev_block: hash1,
            time: h1.time + 150,
            merkle_root: [2u8; 32],
            ..h0.clone()
        };
        let hash2 = h2.hash();

        let h3 = BlockHeader {
            prev_block: hash2,
            time: h2.time + 150,
            merkle_root: [3u8; 32],
            ..h0.clone()
        };
        let hash3 = h3.hash();

        let h_fork = BlockHeader {
            prev_block: hash0,
            time: h0.time + 151,
            merkle_root: [4u8; 32],
            ..h0.clone()
        };
        let hash_fork = h_fork.hash();

        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[h0, h1, h2, h3, h_fork],
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert headers");
        chainstate.commit_batch(hdr_batch).expect("commit headers");

        // Mark h1 (ancestor), h2 (target), h3 (descendant), and unrelated sibling h_fork as
        // failed, and reset best_header to genesis h0.
        let mut fail_batch = WriteBatch::new();
        chainstate
            .mark_header_failed(&mut fail_batch, &hash1)
            .expect("mark h1 failed");
        chainstate
            .mark_header_failed(&mut fail_batch, &hash2)
            .expect("mark h2 failed");
        chainstate
            .mark_header_failed(&mut fail_batch, &hash3)
            .expect("mark h3 failed");
        chainstate
            .mark_header_failed(&mut fail_batch, &hash_fork)
            .expect("mark fork failed");
        chainstate.index.set_best_header(&mut fail_batch, &hash0);
        chainstate
            .commit_batch(fail_batch)
            .expect("commit failures");
        assert_eq!(chainstate.best_header().unwrap().unwrap().hash, hash0);

        // Reconsidering middle descendant h2 must clear failed ancestor h1, h2 itself, AND
        // failed descendant h3, promote best_header to h3, and leave unrelated h_fork failed.
        assert!(chainstate.reconsider_block(&hash2).unwrap());
        assert!(!chainstate
            .header_entry(&hash1)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(!chainstate
            .header_entry(&hash2)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(!chainstate
            .header_entry(&hash3)
            .unwrap()
            .unwrap()
            .is_failed());
        assert!(chainstate
            .header_entry(&hash_fork)
            .unwrap()
            .unwrap()
            .is_failed());
        assert_eq!(chainstate.best_header().unwrap().unwrap().hash, hash3);

        // Also verify reconsidering an unfailed descendant whose ancestor is failed clears the
        // ancestor and promotes best_header to the descendant.
        let mut fail_anc_batch = WriteBatch::new();
        chainstate
            .mark_header_failed(&mut fail_anc_batch, &hash1)
            .expect("mark h1 failed again");
        chainstate
            .index
            .set_best_header(&mut fail_anc_batch, &hash0);
        chainstate
            .commit_batch(fail_anc_batch)
            .expect("commit ancestor failure");
        assert_eq!(chainstate.best_header().unwrap().unwrap().hash, hash0);

        assert!(chainstate.reconsider_block(&hash2).unwrap());
        assert!(!chainstate
            .header_entry(&hash1)
            .unwrap()
            .unwrap()
            .is_failed());
        assert_eq!(chainstate.best_header().unwrap().unwrap().hash, hash3);
    }

    #[test]
    fn connect_block_rejects_p2sh_sigops_over_limit() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();

        // Redeem script containing 500 unprefixed OP_CHECKMULTISIG opcodes => 10,000 P2SH sigops each.
        let redeem = vec![0xaeu8; 500];
        let redeem_hash = hash160(&redeem);
        let mut p2sh_spk = vec![0xa9, 0x14];
        p2sh_spk.extend_from_slice(&redeem_hash);
        p2sh_spk.push(0x87);

        let mut script_sig = vec![0x4d]; // OP_PUSHDATA2
        script_sig.extend_from_slice(&(redeem.len() as u16).to_le_bytes());
        script_sig.extend_from_slice(&redeem);

        // Seed 3 P2SH UTXOs (3 * 10,000 = 30,000 > MAX_BLOCK_SIGOPS = 20,000), while legacy sigops = 0.
        let mut seed_batch = WriteBatch::new();
        let mut inputs = Vec::new();
        for i in 0..3u32 {
            let outpoint = OutPoint {
                hash: [0x33; 32],
                index: i,
            };
            let entry = UtxoEntry {
                value: 1_000,
                script_pubkey: p2sh_spk.clone(),
                height: 0,
                is_coinbase: false,
            };
            chainstate.utxos.put(&mut seed_batch, &outpoint, &entry);
            inputs.push(TxIn {
                prevout: outpoint,
                script_sig: script_sig.clone(),
                sequence: u32::MAX,
            });
        }
        chainstate.commit_batch(seed_batch).expect("seed utxos");

        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 0,
                script_pubkey: vec![0x51],
            }],
        );
        let spend_tx = make_tx(
            inputs,
            vec![TxOut {
                value: 3_000,
                script_pubkey: vec![0x51],
            }],
        );
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: current_time_secs() as u32,
            bits: block_bits_from_params(&params.consensus),
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        params.consensus.hash_genesis_block = header.hash();
        let mut hbatch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut hbatch,
                false,
            )
            .expect("insert header");
        chainstate.commit_batch(hbatch).expect("commit header");

        let block = Block {
            header,
            transactions: vec![coinbase, spend_tx],
        };
        let err = chainstate
            .connect_block(
                &block,
                0,
                &params,
                &ValidationFlags::default(),
                true,
                None,
                None,
                None,
                None,
            )
            .expect_err("must reject block exceeding P2SH sigops");
        assert!(
            matches!(
                err,
                ChainStateError::Validation(ValidationError::InvalidBlock(
                    "block sigops limit exceeded"
                ))
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn unspendable_outputs_are_pruned_from_utxo_set_and_stats_across_disconnect() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();

        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![
                TxOut {
                    value: 1_000,
                    script_pubkey: vec![0x51], // spendable
                },
                TxOut {
                    value: 500,
                    script_pubkey: vec![0x6a, 0x04, 1, 2, 3, 4], // OP_RETURN
                },
                TxOut {
                    value: 250,
                    script_pubkey: vec![0x51; MAX_SCRIPT_SIZE + 1], // > MAX_SCRIPT_SIZE
                },
            ],
        );
        let cb_txid = coinbase.txid().expect("cb txid");
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: current_time_secs() as u32,
            bits: block_bits_from_params(&params.consensus),
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let block_hash = header.hash();
        params.consensus.hash_genesis_block = block_hash;
        let mut hbatch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut hbatch,
                false,
            )
            .expect("insert header");
        chainstate.commit_batch(hbatch).expect("commit header");

        let block = Block {
            header,
            transactions: vec![coinbase],
        };
        let batch = chainstate
            .connect_block(
                &block,
                0,
                &params,
                &ValidationFlags::default(),
                true,
                None,
                None,
                None,
                None,
            )
            .expect("connect");
        chainstate.commit_batch(batch).expect("commit");

        // Only vout[0] is spendable; OP_RETURN and oversized scripts are pruned.
        assert!(chainstate
            .utxo_exists(&OutPoint {
                hash: cb_txid,
                index: 0,
            })
            .expect("vout0"));
        assert!(!chainstate
            .utxo_exists(&OutPoint {
                hash: cb_txid,
                index: 1,
            })
            .expect("vout1"));
        assert!(!chainstate
            .utxo_exists(&OutPoint {
                hash: cb_txid,
                index: 2,
            })
            .expect("vout2"));
        assert_eq!(
            chainstate.utxo_stats().expect("stats"),
            Some(UtxoStats {
                txouts: 1,
                total_amount: 1_000,
            })
        );
        assert_eq!(
            chainstate.compute_utxo_stats().expect("recompute stats"),
            UtxoStats {
                txouts: 1,
                total_amount: 1_000,
            }
        );

        let disconnect_batch = chainstate
            .disconnect_block(&block_hash)
            .expect("disconnect");
        chainstate
            .commit_batch(disconnect_batch)
            .expect("commit disconnect");
        assert_eq!(
            chainstate.utxo_stats().expect("stats after disconnect"),
            Some(UtxoStats {
                txouts: 0,
                total_amount: 0,
            })
        );
    }

    #[test]
    fn connect_block_enforces_bip30_against_unspent_txid() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();

        let dup_coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
        );
        let dup_txid = dup_coinbase.txid().expect("txid");

        // Pre-seed an unspent output for dup_txid.
        let mut seed = WriteBatch::new();
        chainstate.utxos.put(
            &mut seed,
            &OutPoint {
                hash: dup_txid,
                index: 0,
            },
            &UtxoEntry {
                value: 1_000,
                script_pubkey: vec![0x51],
                height: 0,
                is_coinbase: true,
            },
        );
        chainstate.commit_batch(seed).expect("seed");

        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: current_time_secs() as u32,
            bits: block_bits_from_params(&params.consensus),
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        params.consensus.hash_genesis_block = header.hash();
        let mut hbatch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut hbatch,
                false,
            )
            .expect("insert header");
        chainstate.commit_batch(hbatch).expect("commit header");

        let block = Block {
            header,
            transactions: vec![dup_coinbase],
        };
        let err = chainstate
            .connect_block(
                &block,
                0,
                &params,
                &ValidationFlags::default(),
                true,
                None,
                None,
                None,
                None,
            )
            .expect_err("must reject BIP 30 overwrite");
        assert!(
            matches!(
                err,
                ChainStateError::Validation(ValidationError::InvalidBlock("bad-txns-BIP30"))
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn legacy_p2sh_fluxnode_key_respects_halving_and_p2shnodes_gates() {
        let params = chain_params(Network::Mainnet);
        let p2sh_key_entry = params.fluxnode.p2sh_public_keys[0];
        let p2sh_pubkey = hex_to_bytes_cached(p2sh_key_entry.key).expect("hex key");
        let mut p2sh_spk = vec![0xa9, 0x14];
        p2sh_spk.extend_from_slice(&[0x55; 20]);
        p2sh_spk.push(0x87);

        let halving_height =
            params.consensus.upgrades[UpgradeIndex::Halving as usize].activation_height;
        let p2shnodes_height =
            params.consensus.upgrades[UpgradeIndex::P2ShNodes as usize].activation_height;

        // Before Halving: rejected.
        assert!(validate_fluxnode_collateral_script(
            &p2sh_spk,
            halving_height - 1,
            &p2sh_pubkey,
            p2sh_key_entry.valid_from,
            &params,
            None,
        )
        .is_err());

        // Between Halving and P2ShNodes: accepted.
        assert!(validate_fluxnode_collateral_script(
            &p2sh_spk,
            halving_height,
            &p2sh_pubkey,
            p2sh_key_entry.valid_from,
            &params,
            None,
        )
        .is_ok());

        // At/after P2ShNodes: legacy P2SH key retired.
        assert!(validate_fluxnode_collateral_script(
            &p2sh_spk,
            p2shnodes_height,
            &p2sh_pubkey,
            p2sh_key_entry.valid_from,
            &params,
            None,
        )
        .is_err());
    }

    #[test]
    fn parse_multisig_redeem_script_matches_cpp_solver() {
        // 1-of-1 with OP_PUSHDATA4 and 33-byte compressed pubkey must succeed.
        let mut pk = vec![0x02u8; 33];
        pk[1] = 0x11;
        let mut script = vec![0x51, 0x4e, 33, 0, 0, 0];
        script.extend_from_slice(&pk);
        script.extend_from_slice(&[0x51, 0xae]);
        let parsed = parse_multisig_redeem_script(&script).expect("OP_PUSHDATA4 multisig");
        assert_eq!(parsed, vec![pk.clone()]);
        assert_eq!(filter_valid_cpubkeys(parsed), Some(vec![pk.clone()]));

        // Garbage 5-byte push before a valid key must NOT be skipped (old bug).
        let mut bad = vec![0x51, 0x05, 1, 2, 3, 4, 5, 33];
        bad.extend_from_slice(&pk);
        bad.extend_from_slice(&[0x51, 0xae]);
        assert!(parse_multisig_redeem_script(&bad).is_none());

        // 40-byte push satisfies Solver (33..=65) for IsMultiSigRedeemScript,
        // but filter_valid_cpubkeys (ListPubKeysFromMultiSigScript) drops it.
        let mut forty = vec![0x51, 40];
        forty.extend_from_slice(&[0x02u8; 40]);
        forty.extend_from_slice(&[0x51, 0xae]);
        let parsed40 = parse_multisig_redeem_script(&forty).expect("40-byte push in Solver");
        assert_eq!(parsed40.len(), 1);
        assert!(filter_valid_cpubkeys(parsed40).is_none());
    }

    #[test]
    fn next_fluxnode_payee_is_read_only_and_never_evicts_cache() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let params = chain_params(Network::Regtest);

        let secp = Secp256k1::signing_only();
        let pk = secp256k1::PublicKey::from_secret_key(&secp, &make_test_secret_key(3)).serialize();
        let key_id = fluxd_fluxnode::storage::dedupe_key(&pk);
        let collateral = OutPoint {
            hash: [0xaa; 32],
            index: 0,
        };
        let record = FluxnodeRecord {
            collateral: collateral.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 10,
            confirmed_height: 12,
            last_confirmed_height: 12,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: key_id,
            collateral_pubkey: Some(key_id),
            p2sh_script: None,
            delegates: None,
            ip: "127.0.0.1".to_string(),
            ip_raw: None,
        };
        let mut batch = WriteBatch::new();
        batch.put(Column::FluxnodeKey, key_id.0, pk.as_slice());
        batch.put(
            Column::Fluxnode,
            outpoint_key_bytes(&collateral).as_bytes(),
            record.encode(),
        );
        chainstate.utxos.put(
            &mut batch,
            &collateral,
            &UtxoEntry {
                value: 1_000 * COIN,
                script_pubkey: p2pkh_script_for_pubkey(&pk),
                height: 0,
                is_coinbase: false,
            },
        );
        chainstate.commit_batch(batch).expect("seed");

        // C++ GetNextPayment parity: still selects the confirmed node at height 500
        // without mutating/evicting the cache on read.
        let (payee_future, _) = chainstate
            .next_fluxnode_payee(1, 500, &params)
            .expect("query future")
            .expect("confirmed node must still be selected");
        assert_eq!(payee_future, collateral);

        // Repeated query at height 20 returns the exact same node.
        let (payee, _) = chainstate
            .next_fluxnode_payee(1, 20, &params)
            .expect("query valid")
            .expect("cache must not have evicted node on read");
        assert_eq!(payee, collateral);
    }

    #[test]
    fn next_fluxnode_payee_matches_cpp_get_next_payment_parity() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let params = chain_params(Network::Regtest);

        let secp = Secp256k1::signing_only();
        let pk_a =
            secp256k1::PublicKey::from_secret_key(&secp, &make_test_secret_key(11)).serialize();
        let pk_b =
            secp256k1::PublicKey::from_secret_key(&secp, &make_test_secret_key(12)).serialize();
        let key_a = fluxd_fluxnode::storage::dedupe_key(&pk_a);
        let key_b = fluxd_fluxnode::storage::dedupe_key(&pk_b);
        let collateral_a = OutPoint {
            hash: [0x11; 32],
            index: 0,
        };
        let collateral_b = OutPoint {
            hash: [0x22; 32],
            index: 0,
        };

        // Node A is strictly ahead of Node B in deterministic payout order, has NO UTXO
        // (same-block INITIAL confirm + collateral spend edge case), and has an old
        // last_confirmed_height. Node B has a valid UTXO and recent confirmation.
        let record_a = FluxnodeRecord {
            collateral: collateral_a.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 5,
            confirmed_height: 10,
            last_confirmed_height: 10,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: key_a,
            collateral_pubkey: Some(key_a),
            p2sh_script: None,
            delegates: None,
            ip: "127.0.0.1".to_string(),
            ip_raw: None,
        };
        let record_b = FluxnodeRecord {
            collateral: collateral_b.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 15,
            confirmed_height: 20,
            last_confirmed_height: 200,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: key_b,
            collateral_pubkey: Some(key_b),
            p2sh_script: None,
            delegates: None,
            ip: "127.0.0.2".to_string(),
            ip_raw: None,
        };

        let mut batch = WriteBatch::new();
        batch.put(Column::FluxnodeKey, key_a.0, pk_a.as_slice());
        batch.put(Column::FluxnodeKey, key_b.0, pk_b.as_slice());
        batch.put(
            Column::Fluxnode,
            outpoint_key_bytes(&collateral_a).as_bytes(),
            record_a.encode(),
        );
        batch.put(
            Column::Fluxnode,
            outpoint_key_bytes(&collateral_b).as_bytes(),
            record_b.encode(),
        );
        chainstate.utxos.put(
            &mut batch,
            &collateral_b,
            &UtxoEntry {
                value: 1_000 * COIN,
                script_pubkey: p2pkh_script_for_pubkey(&pk_b),
                height: 0,
                is_coinbase: false,
            },
        );
        chainstate.commit_batch(batch).expect("seed");

        // 1. Missing collateral UTXO + expired height on front confirmed Node A MUST NOT
        //    skip to Node B (matches C++ `FluxnodeCache::GetNextPayment`).
        let (payee, script) = chainstate
            .next_fluxnode_payee(1, 500, &params)
            .expect("query payee")
            .expect("must select front confirmed Node A");
        assert_eq!(payee, collateral_a);
        assert_eq!(script, p2pkh_script_for_pubkey(&pk_a));

        // 2. Mismatched collateral UTXO value on front confirmed Node A MUST ALSO NOT
        //    skip to Node B.
        let mut wrong_val_batch = WriteBatch::new();
        chainstate.utxos.put(
            &mut wrong_val_batch,
            &collateral_a,
            &UtxoEntry {
                value: 999 * COIN,
                script_pubkey: p2pkh_script_for_pubkey(&pk_a),
                height: 0,
                is_coinbase: false,
            },
        );
        chainstate
            .commit_batch(wrong_val_batch)
            .expect("seed wrong value");
        let (payee, script) = chainstate
            .next_fluxnode_payee(1, 20, &params)
            .expect("query payee")
            .expect("must still select front confirmed Node A");
        assert_eq!(payee, collateral_a);
        assert_eq!(script, p2pkh_script_for_pubkey(&pk_a));

        // 3. Legacy P2SH signing key on front confirmed node with missing UTXO returns
        //    None (mirrors C++ `GetNextPayment` returning false) rather than skipping to Node B.
        let mainnet_params = chain_params(Network::Mainnet);
        let p2sh_pk_bytes = hex_to_bytes_cached(mainnet_params.fluxnode.p2sh_public_keys[0].key)
            .expect("mainnet p2sh signing key");
        let p2sh_key_id = fluxd_fluxnode::storage::dedupe_key(p2sh_pk_bytes.as_ref());
        let mut record_a_p2sh = record_a;
        record_a_p2sh.collateral_pubkey = Some(p2sh_key_id);
        let mut p2sh_batch = WriteBatch::new();
        p2sh_batch.put(Column::FluxnodeKey, p2sh_key_id.0, p2sh_pk_bytes.as_ref());
        p2sh_batch.put(
            Column::Fluxnode,
            outpoint_key_bytes(&collateral_a).as_bytes(),
            record_a_p2sh.encode(),
        );
        chainstate.utxos.delete(&mut p2sh_batch, &collateral_a);
        chainstate
            .commit_batch(p2sh_batch)
            .expect("seed legacy p2sh");
        assert!(chainstate
            .next_fluxnode_payee(1, 20, &mainnet_params)
            .expect("query legacy p2sh missing utxo")
            .is_none());
    }

    #[test]
    fn spent_collateral_deletes_confirmed_node_even_when_paid_and_disconnect_restores() {
        let store = Arc::new(MemoryStore::new());
        let dir = tempfile::tempdir().expect("tempdir");
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("flatfiles");
        let undo =
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("flatfiles");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        params.fluxnode.start_payments_height = 1;
        params.funding.exchange_height = i64::MAX;
        params.funding.foundation_height = i64::MAX;
        params.swap_pool.start_height = i64::MAX;

        let secp = Secp256k1::signing_only();
        let pk = secp256k1::PublicKey::from_secret_key(&secp, &make_test_secret_key(4)).serialize();
        let key_id = fluxd_fluxnode::storage::dedupe_key(&pk);
        let spk = p2pkh_script_for_pubkey(&pk);
        let collateral = OutPoint {
            hash: [0xbb; 32],
            index: 0,
        };
        let record = FluxnodeRecord {
            collateral: collateral.clone(),
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 1,
            confirmed_height: 2,
            last_confirmed_height: 2,
            last_paid_height: 0,
            collateral_value: 1_000 * COIN,
            operator_pubkey: key_id,
            collateral_pubkey: Some(key_id),
            p2sh_script: None,
            delegates: None,
            ip: "127.0.0.1".to_string(),
            ip_raw: None,
        };
        let prev = [0x95; 32];
        let mut seed = WriteBatch::new();
        seed.put(Column::FluxnodeKey, key_id.0, pk.as_slice());
        seed.put(
            Column::Fluxnode,
            outpoint_key_bytes(&collateral).as_bytes(),
            record.encode(),
        );
        chainstate.utxos.put(
            &mut seed,
            &collateral,
            &UtxoEntry {
                value: 1_000 * COIN,
                script_pubkey: spk.clone(),
                height: 0,
                is_coinbase: false,
            },
        );
        chainstate.index.put_header(
            &mut seed,
            &prev,
            &HeaderEntry {
                prev_hash: [0u8; 32],
                skip_hash: [0u8; 32],
                height: 9,
                time: 1_700_000_000,
                bits: 0x207fffff,
                chainwork: [0u8; 32],
                status: status_with_block(status_with_header(0)),
            },
        );
        seed.put(
            Column::Meta,
            VALUE_POOLS_KEY,
            ValuePools::default().encode(),
        );
        chainstate.index.set_height_hash(&mut seed, 9, &prev);
        chainstate.index.set_best_block(&mut seed, &prev);
        chainstate.commit_batch(seed).expect("seed");

        // Block 10 pays the confirmed Cumulus node AND spends its collateral outpoint!
        let subsidy = block_subsidy(10, &params.consensus);
        let fn_amount = fluxnode_subsidy(10, subsidy, 1, &params.consensus);
        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x01, 10],
                sequence: u32::MAX,
            }],
            vec![
                TxOut {
                    value: subsidy - fn_amount,
                    script_pubkey: vec![0x51],
                },
                TxOut {
                    value: fn_amount,
                    script_pubkey: spk,
                },
            ],
        );
        let spend_collateral = make_tx(
            vec![TxIn {
                prevout: collateral.clone(),
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000 * COIN,
                script_pubkey: vec![0x51],
            }],
        );
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: prev,
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_030,
            bits: 0x207fffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash10 = header.hash();
        let mut hbatch = WriteBatch::new();
        chainstate.index.put_header(
            &mut hbatch,
            &hash10,
            &HeaderEntry {
                prev_hash: prev,
                skip_hash: prev,
                height: 10,
                time: header.time,
                bits: header.bits,
                chainwork: [0u8; 32],
                status: status_with_header(0),
            },
        );
        chainstate.commit_batch(hbatch).expect("commit header");

        let block = Block {
            header,
            transactions: vec![coinbase, spend_collateral],
        };
        let batch = chainstate
            .connect_block(
                &block,
                10,
                &params,
                &ValidationFlags::default(),
                true,
                None,
                None,
                None,
                None,
            )
            .expect("connect block 10");
        chainstate.commit_batch(batch).expect("commit block 10");

        // Node MUST be deleted (NOT resurrected by paid_fluxnodes update!).
        assert!(chainstate
            .fluxnode_record(&collateral)
            .expect("query")
            .is_none());
        assert!(chainstate
            .next_fluxnode_payee(1, 10, &params)
            .expect("payee")
            .is_none());

        // Disconnect block 10: node MUST be restored with original last_paid_height = 0!
        let undo_batch = chainstate.disconnect_block(&hash10).expect("disconnect 10");
        chainstate.commit_batch(undo_batch).expect("commit undo 10");
        let restored = chainstate
            .fluxnode_record(&collateral)
            .expect("restored")
            .expect("must exist");
        assert_eq!(restored.status, FluxnodeStatus::Confirmed);
        assert_eq!(restored.last_paid_height, 0);
        let (payee, _) = chainstate
            .next_fluxnode_payee(1, 9, &params)
            .expect("payee restored")
            .expect("must be next payee");
        assert_eq!(payee, collateral);
    }

    #[test]
    fn recover_flatfiles_truncates_uncommitted_tail_and_rejects_truncated_tip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        let flags = ValidationFlags::default();

        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
        );
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let genesis_hash = header.hash();
        params.consensus.hash_genesis_block = genesis_hash;
        let genesis = Block {
            header: header.clone(),
            transactions: vec![coinbase],
        };
        let mut hbatch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut hbatch,
                false,
            )
            .expect("insert genesis header");
        chainstate
            .commit_batch(hbatch)
            .expect("commit genesis header");
        let batch = chainstate
            .connect_block(&genesis, 0, &params, &flags, true, None, None, None, None)
            .expect("connect genesis");
        chainstate.commit_batch(batch).expect("commit genesis");

        let committed_block_len = chainstate
            .meta_u64_le(META_BLOCK_FILES_LAST_LEN_KEY)
            .expect("meta")
            .expect("committed block len");
        let committed_undo_len = chainstate
            .meta_u64_le(META_UNDO_FILES_LAST_LEN_KEY)
            .expect("meta")
            .expect("committed undo len");

        // Simulate uncommitted flatfile appends written just before a crash.
        let _ = chainstate
            .blocks
            .append(b"uncommitted_block_tail")
            .expect("append block tail");
        let _ = chainstate
            .undo
            .append(b"uncommitted_undo_tail")
            .expect("append undo tail");
        assert!(chainstate.blocks.file_len(0).expect("len").unwrap() > committed_block_len);
        assert!(chainstate.undo.file_len(0).expect("len").unwrap() > committed_undo_len);

        let stats = chainstate
            .recover_flatfiles_on_startup()
            .expect("recover tails");
        assert_eq!(stats.block_files_recovered, 1);
        assert_eq!(stats.undo_files_recovered, 1);
        assert_eq!(
            chainstate.blocks.file_len(0).expect("len"),
            Some(committed_block_len)
        );
        assert_eq!(
            chainstate.undo.file_len(0).expect("len"),
            Some(committed_undo_len)
        );
        let tip_loc = chainstate
            .block_location(&genesis_hash)
            .expect("loc")
            .expect("genesis loc");
        assert!(chainstate.read_block(tip_loc).is_ok());

        // Now corrupt the block file by truncating below committed tip length: startup must fail.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.path().join("data00000.dat"))
            .expect("open data00000");
        file.set_len(committed_block_len - 5).expect("truncate");
        file.sync_data().expect("sync");
        assert!(matches!(
            chainstate.recover_flatfiles_on_startup(),
            Err(ChainStateError::CorruptIndex(_))
        ));
    }

    #[test]
    fn disconnect_block_rejects_corrupt_undo_checksum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        let flags = ValidationFlags::default();

        let coinbase = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
        );
        let header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let genesis_hash = header.hash();
        params.consensus.hash_genesis_block = genesis_hash;
        let genesis = Block {
            header: header.clone(),
            transactions: vec![coinbase],
        };
        let mut hbatch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header),
                &params.consensus,
                &mut hbatch,
                false,
            )
            .expect("insert genesis header");
        chainstate
            .commit_batch(hbatch)
            .expect("commit genesis header");
        let batch = chainstate
            .connect_block(&genesis, 0, &params, &flags, true, None, None, None, None)
            .expect("connect genesis");
        chainstate.commit_batch(batch).expect("commit genesis");

        // Corrupt one byte inside undo00000.dat payload (after the 4-byte record length).
        let undo_path = dir.path().join("undo00000.dat");
        let mut undo_bytes = std::fs::read(&undo_path).expect("read undo file");
        assert!(undo_bytes.len() > 8);
        undo_bytes[5] ^= 0xff;
        std::fs::write(&undo_path, &undo_bytes).expect("write corrupt undo");

        assert!(matches!(
            chainstate.disconnect_block(&genesis_hash),
            Err(ChainStateError::CorruptIndex(
                "corrupt or mismatched block undo entry"
            ))
        ));
    }

    #[test]
    fn prune_flatfiles_clears_index_flags_writes_marker_and_cleans_stray_files_on_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        // Small max_file_size so block 0 lands in file 0 and block 1 rolls into file 1.
        let blocks = FlatFileStore::new(dir.path(), 128).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 128).expect("undo");
        let chainstate = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            blocks,
            undo,
            1024,
            ChainStateOptions::lite(),
        );
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        let flags = ValidationFlags::default();

        let coinbase0 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
        );
        let header0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = header0.hash();
        params.consensus.hash_genesis_block = hash0;
        let block0 = Block {
            header: header0.clone(),
            transactions: vec![coinbase0],
        };
        let mut hbatch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header0),
                &params.consensus,
                &mut hbatch,
                false,
            )
            .expect("insert h0");
        chainstate.commit_batch(hbatch).expect("commit h0");
        let b0 = chainstate
            .connect_block(&block0, 0, &params, &flags, true, None, None, None, None)
            .expect("connect 0");
        chainstate.commit_batch(b0).expect("commit 0");

        let coinbase1 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x01, 0x01],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
        );
        let header1 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: hash0,
            merkle_root: [1u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_030,
            bits: 0x200f_0f0f,
            nonce: [1u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let block1 = Block {
            header: header1.clone(),
            transactions: vec![coinbase1],
        };
        let mut hbatch1 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header1),
                &params.consensus,
                &mut hbatch1,
                false,
            )
            .expect("insert h1");
        chainstate.commit_batch(hbatch1).expect("commit h1");
        let b1 = chainstate
            .connect_block(&block1, 1, &params, &flags, true, None, None, None, None)
            .expect("connect 1");
        chainstate.commit_batch(b1).expect("commit 1");

        // Block 0 is in file 0, block 1 is in file 1.
        assert_eq!(
            chainstate.block_location(&hash0).unwrap().unwrap().file_id,
            0
        );
        assert!(dir.path().join("data00000.dat").exists());
        assert!(dir.path().join("data00001.dat").exists());

        // Simulate upgrading an old lite database just before its next prune.
        let mut legacy = WriteBatch::new();
        legacy.delete(Column::BlockHeader, hash0);
        chainstate.commit_batch(legacy).unwrap();
        let retained = chainstate.block_header_bytes(&hash0).unwrap().unwrap();
        assert_eq!(
            BlockHeader::consensus_decode(&retained).unwrap().hash(),
            hash0
        );

        // Prune file 0 directly at prune_height = 0.
        chainstate
            .prune_flatfiles_kind(FlatFileKind::Blocks, 0)
            .expect("prune blocks");
        assert!(!dir.path().join("data00000.dat").exists());
        assert!(dir.path().join("data00001.dat").exists());
        assert!(dir.path().join(".pruned").exists());
        let entry0 = chainstate
            .block_index_entry(&hash0)
            .expect("entry0")
            .expect("present");
        assert_eq!(entry0.status & STATUS_HAVE_DATA, 0);
        assert!(chainstate.block_location(&hash0).unwrap().is_none());
        assert_eq!(
            chainstate.block_header_bytes(&hash0).unwrap(),
            Some(retained)
        );

        // Simulate a crash after DB metadata committed prune_file=1 but before data00000.dat
        // was unlinked: startup recovery must clean up the stray pruned file.
        std::fs::write(dir.path().join("data00000.dat"), b"stray").expect("write stray");
        let stats = chainstate
            .recover_flatfiles_on_startup()
            .expect("recover stray");
        assert_eq!(stats.block_files_recovered, 1);
        assert!(!dir.path().join("data00000.dat").exists());
    }

    #[test]
    fn compact_headers_insert_below_checkpoint_and_reject_above() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let h0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: vec![0xaa; 32],
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        let h1 = BlockHeader {
            prev_block: hash0,
            time: 1_700_000_120,
            nonce: [1u8; 32],
            ..h0.clone()
        };
        let hash1 = h1.hash();
        let h2 = BlockHeader {
            prev_block: hash1,
            time: 1_700_000_240,
            nonce: [2u8; 32],
            ..h0.clone()
        };
        let hash2 = h2.hash();
        let h3 = BlockHeader {
            prev_block: hash2,
            time: 1_700_000_360,
            nonce: [3u8; 32],
            ..h0.clone()
        };

        params.consensus.hash_genesis_block = hash0;
        params.consensus.checkpoints = vec![
            fluxd_consensus::params::Checkpoint {
                height: 0,
                hash: hash0,
            },
            fluxd_consensus::params::Checkpoint {
                height: 2,
                hash: hash2,
            },
        ];

        // Unanchored pre-checkpoint compact batch [h0, h1] MUST NOT persist or advance best_header.
        let mut unanchored_batch = WriteBatch::new();
        let unanchored = vec![
            CompactBlockHeader::from_header(h0.clone()),
            CompactBlockHeader::from_header(h1.clone()),
        ];
        let unanchored_res = chainstate.insert_compact_headers_batch(
            &unanchored,
            &params.consensus,
            &mut unanchored_batch,
        );
        assert!(matches!(
            unanchored_res,
            Err(ChainStateError::InvalidHeader(
                "compact headers not anchored by checkpoint"
            ))
        ));
        chainstate
            .commit_batch(unanchored_batch)
            .expect("commit empty");
        assert!(chainstate.best_header().expect("best").is_none());

        // Checkpoint-anchored compact batch [h0, h1, h2] matching checkpoint at height 2 MUST succeed.
        let mut batch = WriteBatch::new();
        let compact = vec![
            CompactBlockHeader::from_header(h0),
            CompactBlockHeader::from_header(h1),
            CompactBlockHeader::from_header(h2),
        ];
        let entries = chainstate
            .insert_compact_headers_batch(&compact, &params.consensus, &mut batch)
            .expect("insert checkpoint-anchored compact batch");
        chainstate.commit_batch(batch).expect("commit");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[2].0, hash2);
        assert_eq!(entries[2].1.height, 2);
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash2)
        );

        // Height 3 > latest_checkpoint (2) must be rejected as a PoW compact header
        // in both validation and insertion paths.
        let mut pow_pending = HashMap::new();
        let val_res = chainstate.validate_compact_headers_batch(
            &[CompactBlockHeader::from_header(h3.clone())],
            &params.consensus,
            &mut pow_pending,
        );
        assert!(matches!(
            val_res,
            Err(ChainStateError::InvalidHeader(
                "cmpheaders sent for non-checkpointed block"
            ))
        ));
        let mut batch2 = WriteBatch::new();
        let res = chainstate.insert_compact_headers_batch(
            &[CompactBlockHeader::from_header(h3)],
            &params.consensus,
            &mut batch2,
        );
        assert!(matches!(
            res,
            Err(ChainStateError::InvalidHeader(
                "cmpheaders sent for non-checkpointed block"
            ))
        ));

        // PON compact headers carry the full BlockHeader verbatim, so a straddling
        // C++ v9.1.0 `cmpheaders` batch crossing `latest_checkpoint` into PON blocks
        // must validate and commit cleanly via full header verification.
        let mut pon_params = chain_params(Network::Regtest);
        pon_params.consensus.upgrades[UpgradeIndex::Pon as usize].activation_height = 1;
        let pon_dir = std::env::temp_dir().join(format!(
            "fluxd-cmpheaders-pon-straddle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&pon_dir);
        let pon_store = Arc::new(MemoryStore::new());
        let pon_blocks = FlatFileStore::new(&pon_dir, 1024 * 1024).unwrap();
        let pon_undo = FlatFileStore::new_with_prefix(&pon_dir, "undo", 1024 * 1024).unwrap();
        let pon_cs = ChainState::new(pon_store, pon_blocks, pon_undo);
        let p0 = BlockHeader {
            version: 4,
            prev_block: [0u8; 32],
            merkle_root: [0x11; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let ph0 = p0.hash();
        let p1 = BlockHeader {
            version: fluxd_primitives::block::PON_VERSION,
            prev_block: ph0,
            merkle_root: [0x22; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_030,
            bits: 0x207f_ffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [0x33; 32],
                index: 0,
            },
            block_sig: vec![0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01],
        };
        let ph1 = p1.hash();
        let p2 = BlockHeader {
            version: fluxd_primitives::block::PON_VERSION,
            prev_block: ph1,
            merkle_root: [0x44; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_060,
            bits: 0x207f_ffff,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint {
                hash: [0x55; 32],
                index: 0,
            },
            block_sig: vec![0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01],
        };
        let ph2 = p2.hash();
        pon_params.consensus.hash_genesis_block = ph0;
        pon_params.consensus.checkpoints = vec![
            fluxd_consensus::params::Checkpoint {
                height: 0,
                hash: ph0,
            },
            fluxd_consensus::params::Checkpoint {
                height: 1,
                hash: ph1,
            },
        ];
        let pon_compact = vec![
            CompactBlockHeader::from_header(p0),
            CompactBlockHeader::from_header(p1),
            CompactBlockHeader::from_header(p2),
        ];
        let mut pon_pending = HashMap::new();
        let pon_validated = pon_cs
            .validate_compact_headers_batch(&pon_compact, &pon_params.consensus, &mut pon_pending)
            .expect("straddling PON cmpheaders batch must pass validate_compact_headers_batch");
        assert_eq!(pon_validated.len(), 3);
        assert_eq!(pon_validated[2].0, ph2);
        assert_eq!(pon_validated[2].1.height, 2);
        assert_eq!(pon_pending.get(&ph2).map(|e| e.height), Some(2));
        let mut pon_batch = WriteBatch::new();
        let pon_entries = pon_cs
            .insert_compact_headers_batch(&pon_compact, &pon_params.consensus, &mut pon_batch)
            .expect("straddling PON cmpheaders batch must validate and commit");
        pon_cs.commit_batch(pon_batch).expect("commit pon batch");
        assert_eq!(pon_entries.len(), 3);
        assert_eq!(pon_entries[2].0, ph2);
        assert_eq!(pon_entries[2].1.height, 2);
        let _ = std::fs::remove_dir_all(&pon_dir);
    }

    #[test]
    fn compact_headers_reject_forged_bits_overflow_and_forks_and_allow_full_overwrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(Arc::clone(&store), blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let h0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: vec![0xaa; 32],
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        let h1 = BlockHeader {
            prev_block: hash0,
            time: 1_700_000_120,
            nonce: [1u8; 32],
            ..h0.clone()
        };
        let hash1 = h1.hash();
        let h2 = BlockHeader {
            prev_block: hash1,
            time: 1_700_000_240,
            nonce: [2u8; 32],
            ..h0.clone()
        };
        let hash2 = h2.hash();

        params.consensus.hash_genesis_block = hash0;
        params.consensus.checkpoints = vec![
            fluxd_consensus::params::Checkpoint {
                height: 0,
                hash: hash0,
            },
            fluxd_consensus::params::Checkpoint {
                height: 2,
                hash: hash2,
            },
            fluxd_consensus::params::Checkpoint {
                height: 10,
                hash: [0xee; 32],
            },
        ];

        // Seed genesis header.
        let mut seed_batch = WriteBatch::new();
        chainstate
            .insert_compact_headers_batch(
                &[CompactBlockHeader::from_header(h0.clone())],
                &params.consensus,
                &mut seed_batch,
            )
            .expect("seed genesis");
        chainstate.commit_batch(seed_batch).expect("commit genesis");

        // 1. Single forged compact header with `bits = 0x0300_0001` MUST be rejected
        //    and MUST NOT advance best_header.
        let forged_low_bits = CompactBlockHeader {
            header: BlockHeader {
                prev_block: hash0,
                time: 1_700_000_120,
                bits: 0x0300_0001,
                nonce: [0x99; 32],
                ..h0.clone()
            },
            hash_block: [0x41; 32],
        };
        let mut pending = HashMap::new();
        assert!(matches!(
            chainstate.validate_compact_headers_batch(
                std::slice::from_ref(&forged_low_bits),
                &params.consensus,
                &mut pending,
            ),
            Err(ChainStateError::InvalidHeader("unexpected difficulty bits"))
        ));
        assert!(pending.is_empty());
        let mut bad_batch = WriteBatch::new();
        assert!(chainstate
            .insert_compact_headers_batch(&[forged_low_bits], &params.consensus, &mut bad_batch)
            .is_err());
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash0)
        );

        // 2. Invalid/zero/negative/overflow/above-pow-limit compact bits MUST be rejected.
        for bad_bits in [0x0000_0000u32, 0x1f80_ffff, 0x2501_0000, 0x207f_ffff] {
            let bad_hdr = CompactBlockHeader {
                header: BlockHeader {
                    prev_block: hash0,
                    time: 1_700_000_120,
                    bits: bad_bits,
                    nonce: [0x77; 32],
                    ..h0.clone()
                },
                hash_block: [0x42; 32],
            };
            assert!(
                chainstate
                    .validate_compact_headers_batch(&[bad_hdr], &params.consensus, &mut pending)
                    .is_err(),
                "bits {bad_bits:#x} must be rejected"
            );
        }

        // 3. Two chained max-work compact headers (`bits = 0x0101_0000`) MUST return Err (no panic).
        let max_work_1 = CompactBlockHeader {
            header: BlockHeader {
                prev_block: hash0,
                time: 1_700_000_120,
                bits: 0x0101_0000,
                nonce: [0x11; 32],
                ..h0.clone()
            },
            hash_block: [0x51; 32],
        };
        let max_work_2 = CompactBlockHeader {
            header: BlockHeader {
                prev_block: [0x51; 32],
                time: 1_700_000_240,
                bits: 0x0101_0000,
                nonce: [0x22; 32],
                ..h0.clone()
            },
            hash_block: [0x52; 32],
        };
        assert!(chainstate
            .validate_compact_headers_batch(
                &[max_work_1.clone(), max_work_2.clone()],
                &params.consensus,
                &mut pending,
            )
            .is_err());
        let mut overflow_batch = WriteBatch::new();
        assert!(chainstate
            .insert_compact_headers_batch(
                &[max_work_1, max_work_2],
                &params.consensus,
                &mut overflow_batch,
            )
            .is_err());

        // 4. Direct chainwork overflow on checked_add_chainwork returns Err("chainwork overflow")
        //    without panicking in both compact and full header validation paths.
        let near_max_hash = [0x91; 32];
        let near_max_entry = HeaderEntry {
            prev_hash: [0x90; 32],
            skip_hash: [0u8; 32],
            height: 5,
            time: 1_700_000_500,
            bits: 0x200f_0f0f,
            chainwork: (primitive_types::U256::MAX - primitive_types::U256::from(1u64))
                .to_big_endian(),
            status: status_with_header(0),
        };
        let mut near_max_pending = HashMap::new();
        near_max_pending.insert(near_max_hash, near_max_entry);
        let overflow_child = BlockHeader {
            prev_block: near_max_hash,
            time: 1_700_000_620,
            bits: 0x200f_0f0f,
            nonce: [0x92; 32],
            ..h0.clone()
        };
        let compact_overflow_res = chainstate.validate_compact_headers_batch(
            &[CompactBlockHeader::from_header(overflow_child.clone())],
            &params.consensus,
            &mut near_max_pending,
        );
        assert!(matches!(
            compact_overflow_res,
            Err(ChainStateError::InvalidHeader("chainwork overflow"))
        ));
        let mut full_overflow_cache = HeaderValidationCache::default();
        // Also verify full header path returns Err("chainwork overflow") without panicking.
        let near_max_genesis = HeaderEntry {
            prev_hash: [0u8; 32],
            skip_hash: [0u8; 32],
            height: 0,
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            chainwork: (primitive_types::U256::MAX - primitive_types::U256::from(1u64))
                .to_big_endian(),
            status: status_with_header(0),
        };
        let mut full_pending = HashMap::new();
        full_pending.insert(near_max_hash, near_max_genesis);
        let full_overflow_res = chainstate.validate_headers_batch_with_cache(
            &[overflow_child],
            &params.consensus,
            &mut full_pending,
            false,
            &mut full_overflow_cache,
        );
        assert!(matches!(
            full_overflow_res,
            Err(ChainStateError::InvalidHeader("chainwork overflow"))
        ));

        // 5. Timestamp checks: <= MTP and far future MUST be rejected in compact path.
        let early_hdr = CompactBlockHeader::from_header(BlockHeader {
            prev_block: hash0,
            time: h0.time,
            nonce: [0x31; 32],
            ..h0.clone()
        });
        assert!(matches!(
            chainstate.validate_compact_headers_batch(
                &[early_hdr],
                &params.consensus,
                &mut pending,
            ),
            Err(ChainStateError::InvalidHeader("block timestamp too early"))
        ));
        let future_hdr = CompactBlockHeader::from_header(BlockHeader {
            prev_block: hash0,
            time: u32::MAX,
            nonce: [0x32; 32],
            ..h0.clone()
        });
        assert!(matches!(
            chainstate.validate_compact_headers_batch(
                &[future_hdr],
                &params.consensus,
                &mut pending,
            ),
            Err(ChainStateError::InvalidHeader(
                "block timestamp too far in the future"
            ))
        ));

        // 6. Commit checkpoint-anchored compact batch [h1, h2] -> succeeds and sets compact flag.
        let mut anchored_batch = WriteBatch::new();
        chainstate
            .insert_compact_headers_batch(
                &[
                    CompactBlockHeader::from_header(h1.clone()),
                    CompactBlockHeader::from_header(h2.clone()),
                ],
                &params.consensus,
                &mut anchored_batch,
            )
            .expect("anchored compact batch must succeed");
        chainstate
            .commit_batch(anchored_batch)
            .expect("commit anchored");
        assert_eq!(
            chainstate.best_header().expect("best").map(|t| t.hash),
            Some(hash2)
        );
        assert!(chainstate
            .header_entry(&hash1)
            .expect("entry1")
            .expect("present")
            .is_compact_header());

        // 7. Fork off committed active chain via pre-checkpoint cmpheaders MUST be rejected.
        let fork_h1 = CompactBlockHeader::from_header(BlockHeader {
            prev_block: hash0,
            time: 1_700_000_121,
            nonce: [0xaa; 32],
            ..h0.clone()
        });
        assert!(matches!(
            chainstate.validate_compact_headers_batch(&[fork_h1], &params.consensus, &mut pending),
            Err(ChainStateError::InvalidHeader(
                "compact header forks from active header chain"
            ))
        ));

        // 8. Full headers (`insert_headers_batch_with_pow`) MUST overwrite compact-derived entries
        //    (even if a compact entry had poisoned metadata), clearing `STATUS_COMPACT_HEADER`
        //    and storing full BlockHeader bytes.
        let poisoned_entry = HeaderEntry {
            prev_hash: [0xff; 32],
            skip_hash: [0u8; 32],
            height: 99,
            time: 123,
            bits: 0x1d00_ffff,
            chainwork: [0u8; 32],
            status: status_with_compact_header(status_with_header(0)),
        };
        let mut poison_batch = WriteBatch::new();
        chainstate
            .index
            .put_header(&mut poison_batch, &hash1, &poisoned_entry);
        chainstate
            .commit_batch(poison_batch)
            .expect("seed poisoned compact");
        assert_eq!(
            chainstate.header_entry(&hash1).unwrap().unwrap().prev_hash,
            [0xff; 32]
        );

        let mut full_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                &[h0.clone(), h1.clone(), h2.clone()],
                &params.consensus,
                &mut full_batch,
                false,
            )
            .expect("full headers overwrite compact entries");
        chainstate
            .commit_batch(full_batch)
            .expect("commit full headers");

        let repaired_h1 = chainstate
            .header_entry(&hash1)
            .expect("entry1")
            .expect("present");
        assert!(!repaired_h1.is_compact_header());
        assert_eq!(repaired_h1.prev_hash, hash0);
        assert_eq!(repaired_h1.height, 1);
        assert_eq!(repaired_h1.time, h1.time);
        assert_eq!(repaired_h1.bits, h1.bits);
        assert!(store
            .get(Column::BlockHeader, &hash1)
            .expect("get raw header")
            .is_some());
    }

    #[test]
    fn slab_lru_cache_evicts_lru_and_stays_strictly_bounded_under_churn() {
        let mut cache = SlabLruCache::<u32, u32>::new(3);
        cache.insert(1, 10);
        cache.insert(2, 20);
        cache.insert(3, 30);
        // Touch key 1 so key 2 becomes LRU.
        assert_eq!(cache.get(&1), Some(&10));
        cache.insert(4, 40);
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&1), Some(&10));
        assert_eq!(cache.get(&3), Some(&30));
        assert_eq!(cache.get(&4), Some(&40));

        // Removing and inserting 100k keys must never grow the slab beyond capacity.
        let mut churn = SlabLruCache::<u64, Box<[u8]>>::new(64);
        for i in 0u64..100_000 {
            churn.insert(i, vec![i as u8; 16].into_boxed_slice());
            if i % 3 == 0 {
                let _ = churn.get(&i);
            }
            if i >= 16 {
                churn.remove(&(i - 16));
            }
        }
        assert!(churn.nodes.len() <= 64);
        assert!(churn.free_list.len() <= 64);
        assert!(churn.map.len() <= 64);
        assert_eq!(churn.map.len() + churn.free_list.len(), churn.nodes.len());

        // Zero-capacity cache must never store anything.
        let mut zero = SlabLruCache::<u32, u32>::new(0);
        zero.insert(1, 1);
        assert_eq!(zero.get(&1), None);
        assert!(zero.nodes.is_empty());

        // trim_to retains the most-recently-used entries and shrinks backing allocations.
        let mut big = SlabLruCache::<u32, u32>::new(1024);
        for i in 0..500u32 {
            big.insert(i, i * 10);
        }
        assert_eq!(big.get(&5), Some(&50)); // promote key 5 to MRU
        let evicted = big.trim_to(4);
        assert_eq!(evicted, 496);
        assert_eq!(big.map.len(), 4);
        assert!(big.nodes.capacity() <= 16);
        assert_eq!(big.get(&5), Some(&50));
        assert_eq!(big.get(&499), Some(&4990));
        assert_eq!(big.get(&498), Some(&4980));
        assert_eq!(big.get(&497), Some(&4970));
        assert_eq!(big.get(&496), None);
    }

    #[test]
    fn assume_valid_checkpoints_only_skips_scripts_on_verified_checkpoint_ancestors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new(store, blocks, undo);
        let mut params = chain_params(Network::Regtest);

        let h0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0x10; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: vec![0xaa; 32],
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        params.consensus.hash_genesis_block = hash0;

        let h1 = BlockHeader {
            prev_block: hash0,
            time: h0.time + 120,
            nonce: [1u8; 32],
            ..h0.clone()
        };
        let hash1 = h1.hash();

        let h2 = BlockHeader {
            prev_block: hash1,
            time: h1.time + 120,
            nonce: [2u8; 32],
            ..h0.clone()
        };
        let hash2 = h2.hash();

        // Competing side fork at height 1 (same height as h1, NOT an ancestor of checkpoint h2).
        let h1_fork = BlockHeader {
            prev_block: hash0,
            time: h0.time + 121,
            nonce: [9u8; 32],
            ..h0.clone()
        };
        let hash1_fork = h1_fork.hash();

        // Post-checkpoint block at height 3 (above checkpoint h2).
        let h3 = BlockHeader {
            prev_block: hash2,
            time: h2.time + 120,
            nonce: [3u8; 32],
            ..h0.clone()
        };
        let hash3 = h3.hash();

        params.consensus.checkpoints = vec![
            fluxd_consensus::params::Checkpoint {
                height: 0,
                hash: hash0,
            },
            fluxd_consensus::params::Checkpoint {
                height: 2,
                hash: hash2,
            },
        ];

        let mut batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&[h0, h1, h2, h3], &params.consensus, &mut batch, false)
            .expect("insert main chain headers");
        chainstate.commit_batch(batch).expect("commit main headers");
        let mut fork_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(&[h1_fork], &params.consensus, &mut fork_batch, false)
            .expect("insert side fork header");
        chainstate
            .commit_batch(fork_batch)
            .expect("commit side fork header");

        // Verified ancestors of checkpoint h2 (heights 0, 1, 2) return true.
        assert!(chainstate
            .is_checkpoint_ancestor(&hash0, 0, &params.consensus)
            .unwrap());
        assert!(chainstate
            .is_checkpoint_ancestor(&hash1, 1, &params.consensus)
            .unwrap());
        assert!(chainstate
            .is_checkpoint_ancestor(&hash2, 2, &params.consensus)
            .unwrap());

        // Side fork at height 1 is NOT an ancestor of checkpoint h2.
        assert!(!chainstate
            .is_checkpoint_ancestor(&hash1_fork, 1, &params.consensus)
            .unwrap());

        // Block above latest checkpoint is NOT an ancestor of checkpoint h2.
        assert!(!chainstate
            .is_checkpoint_ancestor(&hash3, 3, &params.consensus)
            .unwrap());
    }

    #[test]
    fn insert_headers_batch_populates_skip_pointers_for_all_headers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 1024 * 1024).unwrap();
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 1024 * 1024).unwrap();
        let chainstate = ChainState::new(store, blocks, undo);
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        let bits = block_bits_from_params(&params.consensus);

        let mut headers = Vec::with_capacity(32);
        let mut prev = [0u8; 32];
        for h in 0..32i32 {
            let header = BlockHeader {
                version: fluxd_primitives::block::CURRENT_VERSION,
                prev_block: prev,
                merkle_root: [h as u8; 32],
                final_sapling_root: [0u8; 32],
                time: 1_700_000_000 + (h as u32) * 120,
                bits,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            if h == 0 {
                params.consensus.hash_genesis_block = header.hash();
            }
            prev = header.hash();
            headers.push(header);
        }

        let mut batch = WriteBatch::new();
        let inserted = chainstate
            .insert_headers_batch_with_pow(&headers, &params.consensus, &mut batch, false)
            .expect("insert 32 full headers in one batch");
        chainstate.commit_batch(batch).expect("commit headers");

        for (height, (hash, entry)) in inserted.iter().enumerate() {
            if height == 0 {
                assert_eq!(entry.skip_hash, [0u8; 32]);
            } else {
                let expected_skip_height = get_skip_height(height as i32) as usize;
                assert_eq!(
                    entry.skip_hash, inserted[expected_skip_height].0,
                    "skip_hash mismatch at height {height}"
                );
            }
            assert_eq!(
                chainstate.header_ancestor_hash(hash, 0).unwrap(),
                Some(inserted[0].0)
            );
        }
    }

    #[test]
    fn has_unconnected_blocks_tracks_put_and_delete_across_commits() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 1024 * 1024).unwrap();
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 1024 * 1024).unwrap();
        let chainstate = ChainState::new(store, blocks, undo);
        let h1 = [0x11u8; 32];
        let h2 = [0x22u8; 32];

        assert!(!chainstate.has_unconnected_blocks());
        assert!(chainstate.unconnected_block_bytes(&h1).unwrap().is_none());

        let mut batch = WriteBatch::new();
        chainstate.store_unconnected_block_bytes(&mut batch, &h1, &[1, 2, 3]);
        chainstate.store_unconnected_block_bytes(&mut batch, &h2, &[4, 5, 6]);
        chainstate.commit_batch(batch).unwrap();
        assert!(chainstate.has_unconnected_blocks());
        assert_eq!(
            chainstate.unconnected_block_bytes(&h1).unwrap(),
            Some(vec![1, 2, 3])
        );

        let mut del1 = WriteBatch::new();
        chainstate.delete_unconnected_block(&mut del1, &h1);
        chainstate.commit_batch(del1).unwrap();
        assert!(chainstate.has_unconnected_blocks());
        assert!(chainstate.unconnected_block_bytes(&h1).unwrap().is_none());
        assert_eq!(
            chainstate.unconnected_block_bytes(&h2).unwrap(),
            Some(vec![4, 5, 6])
        );

        let mut del2 = WriteBatch::new();
        chainstate.delete_unconnected_block(&mut del2, &h2);
        chainstate.commit_batch(del2).unwrap();
        assert!(!chainstate.has_unconnected_blocks());
        assert!(chainstate.unconnected_block_bytes(&h2).unwrap().is_none());
    }

    #[test]
    fn preverify_block_fluxnode_sigs_recovers_start_and_confirm_and_marks_non_poisoning() {
        use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};

        let secp = Secp256k1::signing_only();
        let sign_compact = |sk: &SecretKey, msg: &[u8]| -> Vec<u8> {
            let digest = signed_message_hash(msg);
            let m = Message::from_digest_slice(&digest).unwrap();
            let sig = secp.sign_ecdsa_recoverable(&m, sk);
            let (rec_id, bytes) = sig.serialize_compact();
            let mut out = vec![27u8 + (rec_id.to_i32() as u8) + 4u8];
            out.extend_from_slice(&bytes);
            out
        };

        let sk_col = SecretKey::from_slice(&[0x11; 32]).unwrap();
        let pk_col = PublicKey::from_secret_key(&secp, &sk_col)
            .serialize()
            .to_vec();
        let sk_op = SecretKey::from_slice(&[0x22; 32]).unwrap();
        let pk_op = PublicKey::from_secret_key(&secp, &sk_op)
            .serialize()
            .to_vec();
        let sk_bench = SecretKey::from_slice(&[0x33; 32]).unwrap();
        let pk_bench_hex: &'static str = Box::leak(
            bytes_to_hex(&PublicKey::from_secret_key(&secp, &sk_bench).serialize())
                .into_boxed_str(),
        );
        let bench_keys: &'static [TimedPublicKey] = Box::leak(Box::new([TimedPublicKey {
            key: pk_bench_hex,
            valid_from: 0,
        }]));

        let collateral = OutPoint {
            hash: [0xaa; 32],
            index: 1,
        };
        let mut start_tx = Transaction {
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
                collateral: collateral.clone(),
                collateral_pubkey: pk_col.clone(),
                pubkey: pk_op.clone(),
                sig_time: 1_700_000_000,
                sig: Vec::new(),
            }))),
        };
        let start_txid = start_tx.txid().unwrap();
        let start_msg = hash256_to_hex_bytes(&start_txid);
        if let Some(FluxnodeTx::V5(FluxnodeTxV5::Start(ref mut s))) = start_tx.fluxnode {
            s.sig = sign_compact(&sk_col, &start_msg);
        }

        let mut confirm = FluxnodeConfirmTx {
            collateral: collateral.clone(),
            sig_time: 1_700_000_060,
            benchmark_tier: 1,
            benchmark_sig_time: 1_700_000_060,
            ip: "127.0.0.1:16125".to_string(),
            ip_raw: None,
            update_type: 0,
            sig: Vec::new(),
            benchmark_sig: Vec::new(),
        };
        let op_msg = fluxnode_confirm_message(&confirm);
        confirm.sig = sign_compact(&sk_op, &op_msg);
        let bench_msg = fluxnode_benchmark_message(&confirm);
        confirm.benchmark_sig = sign_compact(&sk_bench, &bench_msg);

        let confirm_tx = Transaction {
            fluxnode: Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm.clone()))),
            ..start_tx.clone()
        };
        let confirm_txid = confirm_tx.txid().unwrap();

        let dummy_coinbase = Transaction {
            version: 1,
            fluxnode: None,
            ..start_tx.clone()
        };
        let cb_txid = dummy_coinbase.txid().unwrap();

        let block = Block {
            header: BlockHeader {
                version: CURRENT_VERSION,
                prev_block: [0u8; 32],
                merkle_root: [0u8; 32],
                final_sapling_root: [0u8; 32],
                time: 1_700_000_100,
                bits: 0x207fffff,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![dummy_coinbase, start_tx, confirm_tx],
        };
        let txids = vec![cb_txid, start_txid, confirm_txid];
        let pre = preverify_block_fluxnode_sigs(&block, &txids, bench_keys);

        assert!(pre.get(0).is_none());
        match pre.get(1) {
            Some(PreverifiedFluxnodeEntry::Start(Ok(pk))) => {
                assert_eq!(pk.as_slice(), pk_col.as_slice())
            }
            other => panic!("expected recovered start pubkey, got {other:?}"),
        }
        match pre.get(2) {
            Some(PreverifiedFluxnodeEntry::Confirm {
                operator: Ok(op),
                benchmark_verified: Ok(()),
            }) => assert_eq!(op.as_slice(), pk_op.as_slice()),
            other => panic!("expected verified confirm entry, got {other:?}"),
        }

        // Tampered benchmark signature must surface exact non-poisoning Fluxnode error.
        let mut bad_block = block.clone();
        if let Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(ref mut c))) =
            bad_block.transactions[2].fluxnode
        {
            c.benchmark_sig[10] ^= 0xff;
        }
        let bad_pre = preverify_block_fluxnode_sigs(&bad_block, &txids, bench_keys);
        match bad_pre.get(2) {
            Some(PreverifiedFluxnodeEntry::Confirm {
                benchmark_verified: Err(msg),
                ..
            }) => {
                assert_eq!(*msg, "fluxnode benchmark signature invalid");
                assert!(ChainStateError::Validation(ValidationError::Fluxnode(msg))
                    .is_non_poisoning_block_error());
            }
            other => panic!("expected benchmark sig err, got {other:?}"),
        }
        assert!(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode start signature invalid"
        ))
        .is_non_poisoning_block_error());
        assert!(ChainStateError::Validation(ValidationError::Fluxnode(
            "fluxnode confirm signature invalid"
        ))
        .is_non_poisoning_block_error());

        // Non-UTF-8 CONFIRM ip bytes must be hashed verbatim in benchmark message.
        let raw_ip = vec![b'1', b'.', b'2', b'.', 0xff, 0xfe];
        let confirm_raw = FluxnodeConfirmTx {
            collateral: collateral.clone(),
            sig_time: 1_700_000_060,
            benchmark_tier: 1,
            benchmark_sig_time: 1_700_000_060,
            update_type: 0,
            ip: String::from_utf8_lossy(&raw_ip).into_owned(),
            ip_raw: Some(raw_ip.clone()),
            sig: vec![0xaa, 0xbb],
            benchmark_sig: Vec::new(),
        };
        assert_eq!(confirm_raw.ip_bytes(), raw_ip.as_slice());
        assert!(confirm_raw.ip.len() > raw_ip.len());
        let bench_raw_msg = fluxnode_benchmark_message(&confirm_raw);
        assert!(bench_raw_msg.ends_with(&raw_ip));
    }

    #[test]
    fn prune_undo_skips_historical_ibd_undo_and_retains_recent_window() {
        assert!(ChainStateOptions::standard().prune_undo);
        assert!(!ChainStateOptions::standard().prune_blocks);
        assert!(ChainStateOptions::full().prune_undo);
        assert!(!ChainStateOptions::full().prune_blocks);

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let chainstate = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            blocks,
            undo,
            1024,
            ChainStateOptions::standard(),
        );
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        let flags = ValidationFlags::default();

        // Seed genesis + a synced header tip 500 blocks ahead (simulating historical IBD).
        let h0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: [0u8; 32],
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        params.consensus.hash_genesis_block = hash0;

        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&h0),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert genesis header");
        let tip_hash = [0xee; 32];
        chainstate.index.put_header(
            &mut hdr_batch,
            &tip_hash,
            &HeaderEntry {
                prev_hash: hash0,
                skip_hash: hash0,
                height: 500,
                time: h0.time + 500 * 120,
                bits: h0.bits,
                chainwork: [0xff; 32],
                status: status_with_header(0),
            },
        );
        chainstate.index.set_best_header(&mut hdr_batch, &tip_hash);
        chainstate.commit_batch(hdr_batch).expect("commit headers");

        // Connect genesis (height 0, 500 blocks behind header tip): must skip undo flatfile write!
        let coinbase0 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x00, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
        );
        let genesis = Block {
            header: h0,
            transactions: vec![coinbase0],
        };
        let b0 = chainstate
            .connect_block(&genesis, 0, &params, &flags, true, None, None, None, None)
            .expect("connect historical genesis");
        chainstate.commit_batch(b0).expect("commit genesis");

        let idx0 = chainstate
            .block_index_entry(&hash0)
            .expect("read block index")
            .expect("genesis block index");
        assert_eq!(idx0.status, STATUS_HAVE_DATA);
        assert!(idx0.undo.is_none());
        assert_eq!(chainstate.undo.file_len(0).expect("undo len"), None);
        // Startup recovery must accept blocks without undo cleanly.
        chainstate
            .recover_flatfiles_on_startup()
            .expect("recover without historical undo");
    }

    #[test]
    fn post_ibd_cache_caps_bound_growth_until_ibd_capacities_restored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let ibd_utxo_cap = 40_000usize;
        let chainstate = ChainState::new_with_utxo_cache_capacity(
            Arc::clone(&store),
            blocks,
            undo,
            ibd_utxo_cap,
        );

        let make_hash = |i: u32| -> Hash256 {
            let mut hash = [0u8; 32];
            hash[..4].copy_from_slice(&i.to_le_bytes());
            hash
        };
        let make_outpoint_key = |i: u32| -> OutPointKey {
            outpoint_key_bytes(&OutPoint {
                hash: make_hash(i),
                index: i,
            })
        };
        let dummy_header = |height: i32| HeaderEntry {
            prev_hash: [0u8; 32],
            skip_hash: [0u8; 32],
            height,
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            chainwork: [0u8; 32],
            status: status_with_header(0),
        };

        // Lower effective cache capacities for post-IBD steady-state tip sync.
        let _ = chainstate.trim_caches_post_ibd();

        // Inserting more items than the steady-state caps must stay strictly bounded.
        {
            let mut utxos = chainstate.utxo_cache.lock().expect("utxo lock");
            for i in 0u32..33_500 {
                utxos.insert(make_outpoint_key(i), vec![1u8; 8].into_boxed_slice());
            }
            assert_eq!(utxos.inner.capacity, 32_768);
            assert_eq!(utxos.inner.max_capacity, ibd_utxo_cap);
            assert_eq!(utxos.inner.map.len(), 32_768);
            assert_eq!(utxos.inner.nodes.len(), 32_768);
        }
        {
            let mut headers = chainstate.header_cache.lock().expect("header lock");
            for i in 0u32..4_500 {
                headers.insert(make_hash(i), dummy_header(i as i32));
            }
            assert_eq!(headers.inner.capacity, 4_096);
            assert_eq!(headers.inner.max_capacity, HEADER_CACHE_CAPACITY);
            assert_eq!(headers.inner.map.len(), 4_096);
            assert_eq!(headers.inner.nodes.len(), 4_096);
        }
        {
            let mut fn_keys = chainstate.fluxnode_key_cache.lock().expect("fn key lock");
            for i in 0u32..4_500 {
                fn_keys.insert(make_hash(i), Arc::from(&[2u8; 33][..]));
            }
            assert_eq!(fn_keys.inner.capacity, 4_096);
            assert_eq!(fn_keys.inner.max_capacity, FLUXNODE_KEY_CACHE_CAPACITY);
            assert_eq!(fn_keys.inner.map.len(), 4_096);
            assert_eq!(fn_keys.inner.nodes.len(), 4_096);
        }

        // Restoring IBD cache capacities allows all three caches to grow past steady-state caps again.
        chainstate.restore_ibd_cache_capacities();
        {
            let mut utxos = chainstate.utxo_cache.lock().expect("utxo lock");
            assert_eq!(utxos.inner.capacity, ibd_utxo_cap);
            for i in 100_000u32..100_500 {
                utxos.insert(make_outpoint_key(i), vec![1u8; 8].into_boxed_slice());
            }
            assert_eq!(utxos.inner.map.len(), 32_768 + 500);
        }
        {
            let mut headers = chainstate.header_cache.lock().expect("header lock");
            assert_eq!(headers.inner.capacity, HEADER_CACHE_CAPACITY);
            for i in 100_000u32..100_500 {
                headers.insert(make_hash(i), dummy_header(i as i32));
            }
            assert_eq!(headers.inner.map.len(), 4_096 + 500);
        }
        {
            let mut fn_keys = chainstate.fluxnode_key_cache.lock().expect("fn key lock");
            assert_eq!(fn_keys.inner.capacity, FLUXNODE_KEY_CACHE_CAPACITY);
            for i in 100_000u32..100_500 {
                fn_keys.insert(make_hash(i), Arc::from(&[3u8; 33][..]));
            }
            assert_eq!(fn_keys.inner.map.len(), 4_096 + 500);
        }

        // Trimming again evicts the excess entries back to the steady-state caps.
        let (utxos_evicted, headers_evicted, fn_keys_evicted) = chainstate.trim_caches_post_ibd();
        assert_eq!(utxos_evicted, 500);
        assert_eq!(headers_evicted, 500);
        assert_eq!(fn_keys_evicted, 500);
    }

    #[test]
    fn block_filter_index_connect_match_header_chain_disconnect_and_rebuild() {
        use crate::gcs_filter::{compute_filter_header, match_any_bytes};

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.path(), 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).expect("undo");
        let opts = ChainStateOptions {
            block_filter_index: true,
            prune_undo: false,
            ..ChainStateOptions::standard()
        };
        let chainstate = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            blocks,
            undo,
            1024,
            opts,
        );

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        params.consensus.coinbase_must_be_protected = false;
        params.funding.exchange_height = i64::MAX;
        params.funding.foundation_height = i64::MAX;
        params.swap_pool.start_height = i64::MAX;
        let flags = ValidationFlags::default();

        // Standard P2PKH scripts for genesis, mature spend, output, OP_RETURN, and non-matching query.
        let script_genesis = vec![
            0x76, 0xa9, 0x14, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0x88,
            0xac,
        ];
        let script_miner = vec![
            0x76, 0xa9, 0x14, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 0x88,
            0xac,
        ];
        let script_recipient = vec![
            0x76, 0xa9, 0x14, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 0x88,
            0xac,
        ];
        let script_op_return = vec![0x6a, 0x04, 0xde, 0xad, 0xbe, 0xef];
        let script_unrelated = vec![
            0x76, 0xa9, 0x14, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 0x88,
            0xac,
        ];

        // Build genesis (height 0) with a spendable output (`script_genesis` via anyone-can-spend
        // OP_TRUE wrapper or skipped script checks via prevalidated connect).
        let coinbase0 = make_tx(
            vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x01, 0x00],
                sequence: u32::MAX,
            }],
            vec![TxOut {
                value: 100_000,
                script_pubkey: script_genesis.clone(),
            }],
        );
        let cb0_txid = coinbase0.txid().expect("cb0 txid");
        let h0 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: [0u8; 32],
            merkle_root: cb0_txid,
            final_sapling_root: [0u8; 32],
            time: 1_700_000_000,
            bits: 0x200f_0f0f,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let hash0 = h0.hash();
        params.consensus.hash_genesis_block = hash0;

        let genesis = Block {
            header: h0.clone(),
            transactions: vec![coinbase0],
        };
        let mut hdr_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&h0),
                &params.consensus,
                &mut hdr_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate
            .commit_batch(hdr_batch)
            .expect("commit genesis header");

        let mut block_hashes = vec![hash0];
        let mut prev_hash = hash0;
        let b0 = chainstate
            .connect_block(&genesis, 0, &params, &flags, true, None, None, None, None)
            .expect("connect genesis");
        chainstate.commit_batch(b0).expect("commit genesis");

        // Advance past COINBASE_MATURITY (100 blocks) so genesis coinbase is spendable at height 100.
        let mut block100_saved: Option<Block> = None;
        for height in 1..=100 {
            let cb = make_tx(
                vec![TxIn {
                    prevout: OutPoint::null(),
                    script_sig: vec![0x02, (height & 0xff) as u8, ((height >> 8) & 0xff) as u8],
                    sequence: u32::MAX,
                }],
                vec![TxOut {
                    value: 50_000,
                    script_pubkey: script_miner.clone(),
                }],
            );
            let mut txs = vec![cb];
            if height == 100 {
                // Spend genesis coinbase (`script_genesis`) -> pay `script_recipient` + `OP_RETURN`.
                let spend_tx = make_tx(
                    vec![TxIn {
                        prevout: OutPoint {
                            hash: cb0_txid,
                            index: 0,
                        },
                        script_sig: vec![0x51],
                        sequence: u32::MAX,
                    }],
                    vec![
                        TxOut {
                            value: 90_000,
                            script_pubkey: script_recipient.clone(),
                        },
                        TxOut {
                            value: 0,
                            script_pubkey: script_op_return.clone(),
                        },
                    ],
                );
                txs.push(spend_tx);
            }
            let block_time = 1_700_000_000 + (height as u32) * 120;
            let bits = chainstate
                .next_work_required_bits(
                    &prev_hash,
                    height,
                    i64::from(block_time),
                    &params.consensus,
                )
                .expect("expected bits");
            let header = BlockHeader {
                version: CURRENT_VERSION,
                prev_block: prev_hash,
                merkle_root: [height as u8; 32],
                final_sapling_root: [0u8; 32],
                time: block_time,
                bits,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            let h = header.hash();
            let mut hb = WriteBatch::new();
            chainstate
                .insert_headers_batch_with_pow(
                    std::slice::from_ref(&header),
                    &params.consensus,
                    &mut hb,
                    false,
                )
                .expect("insert header");
            chainstate.commit_batch(hb).expect("commit header");

            let block = Block {
                header,
                transactions: txs,
            };
            if height == 100 {
                block100_saved = Some(block.clone());
            }
            let batch = chainstate
                .connect_block(
                    &block, height, &params, &flags, true, None, None, None, None,
                )
                .expect("connect block");
            chainstate.commit_batch(batch).expect("commit block");
            block_hashes.push(h);
            prev_hash = h;
        }

        // Verify cryptographic filter header chain from genesis [0; 32] across all 101 blocks.
        let mut expected_prev_header = [0u8; 32];
        let mut saved_filters = Vec::new();
        for (height, hash) in block_hashes.iter().enumerate() {
            let (filter_bytes, filter_hash, filter_header) = chainstate
                .block_filter(hash)
                .expect("read filter")
                .expect("filter present");
            assert_eq!(filter_hash, fluxd_primitives::hash::sha256d(&filter_bytes));
            let expected_header = compute_filter_header(&filter_hash, &expected_prev_header);
            assert_eq!(
                filter_header, expected_header,
                "filter header chain mismatch at height {height}"
            );
            expected_prev_header = filter_header;
            saved_filters.push((filter_bytes, filter_hash, filter_header));
        }

        // Block 100 filter must match:
        // - output script (`script_recipient` and `script_miner`)
        // - spent prevout script (`script_genesis`)
        // And must NOT match `OP_RETURN` or `script_unrelated`.
        let hash100 = block_hashes[100];
        let (ref f100_bytes, _, _) = saved_filters[100];
        assert!(match_any_bytes(&hash100, f100_bytes, &[&script_recipient]).expect("match out"));
        assert!(match_any_bytes(&hash100, f100_bytes, &[&script_miner]).expect("match coinbase"));
        assert!(match_any_bytes(&hash100, f100_bytes, &[&script_genesis]).expect("match spent"));
        assert!(!match_any_bytes(&hash100, f100_bytes, &[&script_op_return]).expect("op_return"));
        assert!(!match_any_bytes(&hash100, f100_bytes, &[&script_unrelated]).expect("unrelated"));

        // Reorg: disconnect block 100 and verify both BlockFilter and BlockFilterHeader are removed.
        let disc = chainstate
            .disconnect_block(&hash100)
            .expect("disconnect block 100");
        chainstate.commit_batch(disc).expect("commit disconnect");
        assert!(chainstate
            .block_filter(&hash100)
            .expect("read after disconnect")
            .is_none());
        assert!(chainstate
            .block_filter_header(&hash100)
            .expect("read header after disconnect")
            .is_none());
        // Block 99 remains intact.
        assert_eq!(
            chainstate.block_filter(&block_hashes[99]).expect("read 99"),
            Some(saved_filters[99].clone())
        );

        // Reconnect block 100 and verify the exact filter + chained header are restored.
        let reconnect_batch = chainstate
            .connect_block(
                block100_saved.as_ref().expect("saved block 100"),
                100,
                &params,
                &flags,
                true,
                None,
                None,
                None,
                None,
            )
            .expect("reconnect block 100");
        chainstate
            .commit_batch(reconnect_batch)
            .expect("commit reconnect");
        assert_eq!(
            chainstate.block_filter(&hash100).expect("read reconnected"),
            Some(saved_filters[100].clone())
        );

        // Wipe all filter entries AND all BlockUndo entries to simulate an existing standard node
        // (txindex=0, pruned undo) and rebuild offline with `rebuild_block_filter_index` including
        // block 100's spent prevout!
        let mut wipe = WriteBatch::new();
        for hash in &block_hashes {
            wipe.delete(Column::BlockFilter, *hash);
            wipe.delete(Column::BlockFilterHeader, *hash);
            wipe.delete(Column::BlockUndo, *hash);
        }
        chainstate.commit_batch(wipe).expect("wipe filters + undo");
        assert!(chainstate
            .block_filter(&block_hashes[0])
            .expect("wiped 0")
            .is_none());

        let mut progress_calls = 0usize;
        let rebuilt = chainstate
            .rebuild_block_filter_index(|_, _| progress_calls += 1)
            .expect("rebuild filter index");
        assert_eq!(rebuilt, 101);
        assert_eq!(progress_calls, 101);

        for (height, hash) in block_hashes.iter().enumerate() {
            assert_eq!(
                chainstate
                    .block_filter(hash)
                    .expect("rebuilt read")
                    .expect("rebuilt present"),
                saved_filters[height],
                "rebuilt filter mismatch at height {height}"
            );
        }
    }

    #[test]
    fn prune_flushes_flatfiles_before_overlay_db_sync() {
        use fluxd_storage::overlay::WriteOverlayStore;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct SyncOrderingStore {
            inner: MemoryStore,
            blocks_dir: std::path::PathBuf,
            undo_dir: std::path::PathBuf,
            sync_calls: AtomicUsize,
        }

        impl SyncOrderingStore {
            fn meta_u32(&self, key: &[u8]) -> Option<u32> {
                let bytes = self.inner.get(Column::Meta, key).ok().flatten()?;
                Some(u32::from_le_bytes(bytes.try_into().ok()?))
            }

            fn meta_u64(&self, key: &[u8]) -> Option<u64> {
                let bytes = self.inner.get(Column::Meta, key).ok().flatten()?;
                Some(u64::from_le_bytes(bytes.try_into().ok()?))
            }
        }

        impl KeyValueStore for SyncOrderingStore {
            fn get(&self, column: Column, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
                self.inner.get(column, key)
            }

            fn put(&self, column: Column, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
                self.inner.put(column, key, value)
            }

            fn delete(&self, column: Column, key: &[u8]) -> Result<(), StoreError> {
                self.inner.delete(column, key)
            }

            fn write_batch(&self, batch: &WriteBatch) -> Result<(), StoreError> {
                self.inner.write_batch(batch)
            }

            fn scan_prefix(
                &self,
                column: Column,
                prefix: &[u8],
            ) -> Result<fluxd_storage::ScanResult, StoreError> {
                self.inner.scan_prefix(column, prefix)
            }

            fn for_each_prefix<'a>(
                &self,
                column: Column,
                prefix: &[u8],
                visitor: &mut fluxd_storage::PrefixVisitor<'a>,
            ) -> Result<(), StoreError> {
                self.inner.for_each_prefix(column, prefix, visitor)
            }

            fn snapshot(&self) -> Box<dyn fluxd_storage::ReadSnapshot> {
                self.inner.snapshot()
            }

            fn sync(&self) -> Result<(), StoreError> {
                self.sync_calls.fetch_add(1, Ordering::SeqCst);
                if let (Some(blk_file), Some(blk_len)) = (
                    self.meta_u32(META_BLOCK_FILES_LAST_FILE_KEY),
                    self.meta_u64(META_BLOCK_FILES_LAST_LEN_KEY),
                ) {
                    let path = self.blocks_dir.join(format!("data{blk_file:05}.dat"));
                    let actual_len = std::fs::metadata(&path)
                        .expect("block flatfile must exist before DB sync")
                        .len();
                    assert!(
                        actual_len >= blk_len,
                        "block flatfile {} shorter ({actual_len}) than committed DB metadata ({blk_len}) during store.sync()",
                        path.display()
                    );
                }
                if let (Some(undo_file), Some(undo_len)) = (
                    self.meta_u32(META_UNDO_FILES_LAST_FILE_KEY),
                    self.meta_u64(META_UNDO_FILES_LAST_LEN_KEY),
                ) {
                    let path = self.undo_dir.join(format!("undo{undo_file:05}.dat"));
                    let actual_len = std::fs::metadata(&path)
                        .expect("undo flatfile must exist before DB sync")
                        .len();
                    assert!(
                        actual_len >= undo_len,
                        "undo flatfile {} shorter ({actual_len}) than committed DB metadata ({undo_len}) during store.sync()",
                        path.display()
                    );
                }
                self.inner.sync()
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let blocks_dir = dir.path().join("blocks");
        let undo_dir = dir.path().join("undo");

        let tracking = Arc::new(SyncOrderingStore {
            inner: MemoryStore::new(),
            blocks_dir: blocks_dir.clone(),
            undo_dir: undo_dir.clone(),
            sync_calls: AtomicUsize::new(0),
        });
        let overlay = Arc::new(WriteOverlayStore::new(Arc::clone(&tracking)));
        overlay.enable_buffering();

        // Small max_file_size forces rotation to file 1 after 1-2 blocks while buffered writes
        // remain unflushed in file 1's 256 KiB BufWriter (IBD mode: flatfile_sync_on_append=false).
        let blocks = FlatFileStore::new(&blocks_dir, 450).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(&undo_dir, "undo", 1024 * 1024).expect("undo");
        let chainstate = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&overlay),
            blocks,
            undo,
            4096,
            ChainStateOptions::standard(),
        );
        chainstate.set_flatfile_sync_on_append(false);

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        let flags = ValidationFlags {
            check_pow: false,
            check_pon: false,
            check_script: false,
            check_shielded: false,
            ..Default::default()
        };

        let mut prev_hash = [0u8; 32];
        let mut prev_time = params.consensus.genesis_time;
        for height in 0..=4 {
            let cb = Transaction {
                f_overwintered: false,
                version: 1,
                version_group_id: 0,
                vin: vec![TxIn {
                    prevout: OutPoint::null(),
                    script_sig: vec![0x51 + height as u8, 0x00],
                    sequence: u32::MAX,
                }],
                vout: vec![TxOut {
                    value: block_subsidy(height, &params.consensus),
                    script_pubkey: vec![0x51; 80],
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
            let txid = cb.txid().expect("txid");
            let time = if height == 0 {
                prev_time
            } else {
                prev_time + 150
            };
            let bits = if height == 0 {
                0x207f_ffff
            } else {
                chainstate
                    .next_work_required_bits(&prev_hash, height, time as i64, &params.consensus)
                    .expect("bits")
            };
            let header = BlockHeader {
                version: 4,
                prev_block: prev_hash,
                merkle_root: txid,
                final_sapling_root: [0u8; 32],
                time,
                bits,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            let block = Block {
                header,
                transactions: vec![cb],
            };
            let hash = block.header.hash();
            if height == 0 {
                params.consensus.hash_genesis_block = hash;
            }
            let raw = block.consensus_encode().expect("encode");
            let mut hb = WriteBatch::new();
            chainstate
                .insert_headers_batch_with_pow(
                    std::slice::from_ref(&block.header),
                    &params.consensus,
                    &mut hb,
                    false,
                )
                .expect("insert header");
            chainstate.commit_batch(hb).expect("commit header");
            let batch = chainstate
                .connect_block(
                    &block,
                    height,
                    &params,
                    &flags,
                    false,
                    None,
                    None,
                    Some(&raw),
                    None,
                )
                .expect("connect block");
            chainstate.commit_batch(batch).expect("commit block");
            prev_hash = hash;
            prev_time = time;
        }

        // Confirm that block flatfiles rotated past file 0 AND the active tail file currently has
        // buffered bytes in BufWriter not yet flushed to disk (the exact crash window for M2).
        let last_file = chainstate
            .meta_u32_le(META_BLOCK_FILES_LAST_FILE_KEY)
            .expect("last file")
            .expect("last file present");
        let last_len = chainstate
            .meta_u64_le(META_BLOCK_FILES_LAST_LEN_KEY)
            .expect("last len")
            .expect("last len present");
        assert!(last_file >= 1, "expected flatfile rotation past file 0");
        let active_blk_path = blocks_dir.join(format!("data{last_file:05}.dat"));
        let disk_len_before = std::fs::metadata(&active_blk_path)
            .map(|m| m.len())
            .unwrap_or(0);
        assert!(
            disk_len_before < last_len,
            "expected buffered BufWriter bytes before pruning (disk={disk_len_before}, meta={last_len})"
        );
        assert!(overlay.has_dirty(), "expected dirty overlay before pruning");

        // Trigger pruning; SyncOrderingStore::sync() asserts flatfiles are durable BEFORE DB sync.
        chainstate
            .prune_flatfiles_kind(FlatFileKind::Blocks, 3)
            .expect("prune blocks");
        assert!(
            tracking.sync_calls.load(Ordering::SeqCst) >= 1,
            "expected pruning to sync underlying store"
        );
        drop(chainstate);

        // Simulate abrupt power loss right after pruning (without calling ChainState::sync() again)
        // by reopening against the flushed underlying `tracking` store and running startup recovery.
        let reopened = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&tracking),
            FlatFileStore::new(&blocks_dir, 450).expect("reopen blocks"),
            FlatFileStore::new_with_prefix(&undo_dir, "undo", 1024 * 1024).expect("reopen undo"),
            4096,
            ChainStateOptions::standard(),
        );
        reopened
            .recover_flatfiles_on_startup()
            .expect("startup recovery must succeed after crash immediately following prune");
    }

    #[test]
    fn block_failure_class_covers_every_error_variant() {
        use fluxd_pon::validation::PonError;
        use fluxd_pow::validation::PowError;
        use fluxd_primitives::transaction::TransactionEncodeError;
        use fluxd_shielded::ShieldedError;

        let local_cases: Vec<(&str, ChainStateError)> = vec![
            (
                "Store",
                ChainStateError::Store(StoreError::Backend("disk full".to_string())),
            ),
            (
                "FlatFile",
                ChainStateError::FlatFile(FlatFileError::Io(std::io::Error::other("enospc"))),
            ),
            (
                "CorruptIndex",
                ChainStateError::CorruptIndex("corrupt index"),
            ),
            ("MissingHeader", ChainStateError::MissingHeader),
            (
                "Shielded::MissingParams",
                ChainStateError::Validation(ValidationError::Shielded(
                    ShieldedError::MissingParams("missing sapling".to_string()),
                )),
            ),
            (
                "Shielded::InvalidParams",
                ChainStateError::Validation(ValidationError::Shielded(
                    ShieldedError::InvalidParams("bad checksum".to_string()),
                )),
            ),
            (
                "Shielded::Io",
                ChainStateError::Validation(ValidationError::Shielded(ShieldedError::Io(
                    std::io::Error::other("read failed"),
                ))),
            ),
            (
                "Shielded::Download",
                ChainStateError::Validation(ValidationError::Shielded(ShieldedError::Download(
                    "timeout".to_string(),
                ))),
            ),
            (
                "InvalidHeader::tip_mismatch",
                ChainStateError::InvalidHeader("block does not extend best block tip"),
            ),
            (
                "InvalidHeader::height_mismatch",
                ChainStateError::InvalidHeader("block height does not match header index"),
            ),
            (
                "InvalidHeader::missing_best_block",
                ChainStateError::InvalidHeader("missing best block for non-genesis height"),
            ),
            (
                "InvalidHeader::missing_best_block_disconnect",
                ChainStateError::InvalidHeader("missing best block for disconnect"),
            ),
            (
                "InvalidHeader::does_not_match_tip",
                ChainStateError::InvalidHeader("block does not match best block tip"),
            ),
            (
                "InvalidHeader::invalid_block_file_location",
                ChainStateError::InvalidHeader("invalid block file location"),
            ),
        ];

        for (label, err) in local_cases {
            assert_eq!(
                err.failure_class(),
                BlockFailureClass::LocalError,
                "{label} must classify as LocalError"
            );
            assert!(
                !err.is_poisoning_block_error(),
                "{label} must NOT poison block hash"
            );
            assert!(
                err.is_non_poisoning_block_error(),
                "{label} must be non-poisoning"
            );
            assert!(err.failure_class().is_local());
        }

        let non_committed_cases: Vec<(&str, ChainStateError)> = vec![
            (
                "MerkleMismatch",
                ChainStateError::Validation(ValidationError::MerkleMismatch),
            ),
            (
                "DuplicateTransaction",
                ChainStateError::Validation(ValidationError::DuplicateTransaction),
            ),
            (
                "Pon::SignatureFailure",
                ChainStateError::Validation(ValidationError::Pon(PonError::SignatureFailure(
                    "bad block_sig",
                ))),
            ),
            (
                "InvalidBlock::size_too_large",
                ChainStateError::Validation(ValidationError::InvalidBlock("block size too large")),
            ),
            (
                "InvalidBlock::tx_count_too_large",
                ChainStateError::Validation(ValidationError::InvalidBlock(
                    "block transaction count too large",
                )),
            ),
            (
                "InvalidTransaction::tx_too_large",
                ChainStateError::Validation(ValidationError::InvalidTransaction(
                    "transaction too large",
                )),
            ),
            (
                "Fluxnode::start_sig",
                ChainStateError::Validation(ValidationError::Fluxnode(
                    "fluxnode start signature invalid",
                )),
            ),
            (
                "Fluxnode::confirm_sig",
                ChainStateError::Validation(ValidationError::Fluxnode(
                    "fluxnode confirm signature invalid",
                )),
            ),
            (
                "Fluxnode::benchmark_sig",
                ChainStateError::Validation(ValidationError::Fluxnode(
                    "fluxnode benchmark signature invalid",
                )),
            ),
            (
                "Fluxnode::missing_sigs",
                ChainStateError::Validation(ValidationError::Fluxnode(
                    "fluxnode confirm missing signatures",
                )),
            ),
        ];

        for (label, err) in non_committed_cases {
            assert_eq!(
                err.failure_class(),
                BlockFailureClass::NonCommitted,
                "{label} must classify as NonCommitted"
            );
            assert!(
                !err.is_poisoning_block_error(),
                "{label} must NOT poison block hash"
            );
            assert!(
                err.is_non_poisoning_block_error(),
                "{label} must be non-poisoning"
            );
            assert!(!err.failure_class().is_local());
        }

        let consensus_cases: Vec<(&str, ChainStateError)> = vec![
            (
                "Validation::InvalidBlock",
                ChainStateError::Validation(ValidationError::InvalidBlock(
                    "negative shielded value pool",
                )),
            ),
            (
                "Validation::InvalidTransaction",
                ChainStateError::Validation(ValidationError::InvalidTransaction("bad coinbase")),
            ),
            (
                "Validation::DuplicateInput",
                ChainStateError::Validation(ValidationError::DuplicateInput),
            ),
            (
                "Shielded::InvalidTransaction",
                ChainStateError::Validation(ValidationError::Shielded(
                    ShieldedError::InvalidTransaction("bad sapling proof"),
                )),
            ),
            (
                "Shielded::UnsupportedProof",
                ChainStateError::Validation(ValidationError::Shielded(
                    ShieldedError::UnsupportedProof("unsupported"),
                )),
            ),
            (
                "Shielded::Sighash",
                ChainStateError::Validation(ValidationError::Shielded(ShieldedError::Sighash(
                    "sighash error".to_string(),
                ))),
            ),
            (
                "Pon::InvalidHeader",
                ChainStateError::Validation(ValidationError::Pon(PonError::InvalidHeader(
                    "wrong slot",
                ))),
            ),
            (
                "Pow::HashMismatch",
                ChainStateError::Validation(ValidationError::Pow(PowError::HashMismatch)),
            ),
            (
                "Fluxnode::collateral",
                ChainStateError::Validation(ValidationError::Fluxnode("invalid collateral value")),
            ),
            ("MissingInput", ChainStateError::MissingInput),
            ("ValueOutOfRange", ChainStateError::ValueOutOfRange),
            (
                "Encoding",
                ChainStateError::Validation(ValidationError::Encoding(
                    TransactionEncodeError::InvalidTransactionFormat("bad tx"),
                )),
            ),
            (
                "InvalidHeader::consensus",
                ChainStateError::InvalidHeader("block timestamp too far in the future"),
            ),
        ];

        for (label, err) in consensus_cases {
            assert_eq!(
                err.failure_class(),
                BlockFailureClass::ConsensusInvalid,
                "{label} must classify as ConsensusInvalid"
            );
            assert!(
                err.is_poisoning_block_error(),
                "{label} must poison block hash"
            );
            assert!(
                !err.is_non_poisoning_block_error(),
                "{label} must NOT be non-poisoning"
            );
            assert!(!err.failure_class().is_local());
        }
    }

    #[test]
    fn header_ancestor_hash_guards_against_malformed_skip_and_prev_cycles() {
        use crate::index::encode_header_entry;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(MemoryStore::new());
        let cs = ChainState::new(
            Arc::clone(&store),
            FlatFileStore::new(dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new(dir.path().join("undo"), 1024 * 1024).expect("undo"),
        );

        let hashes: Vec<Hash256> = (0u8..=4).map(|i| [i + 1; 32]).collect();
        let make_entry = |h: i32, prev: Hash256, skip: Hash256| HeaderEntry {
            prev_hash: prev,
            skip_hash: skip,
            height: h,
            time: 1_700_000_000 + (h as u32) * 150,
            bits: 0x207f_ffff,
            chainwork: [0u8; 32],
            status: status_with_header(0),
        };

        // 1. Malformed skip pointers (self-loop on h=4, ascending skip on h=3 -> h=4, wrong-height
        //    skip on h=2 -> h=3) must cleanly fall back to prev_hash and return exact ancestors.
        let mut batch = WriteBatch::new();
        batch.put(
            Column::HeaderIndex,
            hashes[0],
            encode_header_entry(&make_entry(0, [0u8; 32], [0u8; 32])),
        );
        batch.put(
            Column::HeaderIndex,
            hashes[1],
            encode_header_entry(&make_entry(1, hashes[0], hashes[0])),
        );
        batch.put(
            Column::HeaderIndex,
            hashes[2],
            encode_header_entry(&make_entry(2, hashes[1], hashes[3])), // ascending skip!
        );
        batch.put(
            Column::HeaderIndex,
            hashes[3],
            encode_header_entry(&make_entry(3, hashes[2], hashes[4])), // ascending skip!
        );
        batch.put(
            Column::HeaderIndex,
            hashes[4],
            encode_header_entry(&make_entry(4, hashes[3], hashes[4])), // self-loop skip!
        );
        cs.commit_batch(batch).expect("commit malformed skips");

        for target in 0..=4 {
            assert_eq!(
                cs.header_ancestor_hash(&hashes[4], target)
                    .expect("ancestor walk must not loop"),
                Some(hashes[target as usize]),
                "failed to reach ancestor height {target} via prev_hash fallback"
            );
        }

        // 2. Corrupt prev_hash cycle (h=2 -> h=2 self-loop) must return CorruptIndex instead of looping.
        let mut bad_prev = WriteBatch::new();
        bad_prev.put(
            Column::HeaderIndex,
            hashes[2],
            encode_header_entry(&make_entry(2, hashes[2], hashes[2])),
        );
        cs.commit_batch(bad_prev).expect("commit corrupt prev_hash");
        let err = cs
            .header_ancestor_hash(&hashes[4], 0)
            .expect_err("corrupt prev_hash cycle must return error");
        assert!(
            matches!(err, ChainStateError::CorruptIndex(_)),
            "expected CorruptIndex on prev_hash cycle, got {err:?}"
        );
    }

    #[test]
    fn connect_block_negative_shielded_value_pool_is_consensus_validation_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cs = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new(dir.path().join("undo"), 1024 * 1024).expect("undo"),
        );

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height = 1;
        params.consensus.upgrades[UpgradeIndex::Kamiooka.as_usize()].activation_height = 1;

        let flags = ValidationFlags {
            check_pow: false,
            check_pon: false,
            check_script: false,
            check_shielded: false,
            ..Default::default()
        };

        // Connect genesis (sapling value pool starts at 0).
        let cb0 = Transaction {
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
        let txid0 = cb0.txid().expect("txid0");
        let genesis = Block {
            header: BlockHeader {
                version: 4,
                prev_block: [0u8; 32],
                merkle_root: txid0,
                final_sapling_root: [0u8; 32],
                time: params.consensus.genesis_time,
                bits: 0x207f_ffff,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: vec![cb0],
        };
        let hash0 = genesis.header.hash();
        params.consensus.hash_genesis_block = hash0;
        let raw0 = genesis.consensus_encode().expect("raw0");
        let mut hb0 = WriteBatch::new();
        cs.insert_headers_batch_with_pow(
            std::slice::from_ref(&genesis.header),
            &params.consensus,
            &mut hb0,
            false,
        )
        .expect("hdr0");
        cs.commit_batch(hb0).expect("commit hdr0");
        let b0 = cs
            .connect_block(
                &genesis,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&raw0),
                None,
            )
            .expect("connect genesis");
        cs.commit_batch(b0).expect("commit genesis");

        // Seed Sapling anchor so the spend passes anchor lookup and hits the value-pool check.
        let mut anchor_batch = WriteBatch::new();
        anchor_batch.put(Column::AnchorSapling, [0u8; 32], []);
        cs.commit_batch(anchor_batch).expect("seed sapling anchor");

        // Block 1 contains a Sapling v4 tx with positive value_balance (unshielding 1_000 zat
        // from an empty Sapling pool -> drives sapling pool to -1_000).
        let cb1 = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: 0x892f_2085,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x51, 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: block_subsidy(1, &params.consensus),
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
        let spend_tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: 0x892f_2085,
            vin: Vec::new(),
            vout: vec![TxOut {
                value: 1_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 0,
            expiry_height: 0,
            value_balance: 1_000,
            shielded_spends: vec![fluxd_primitives::transaction::SpendDescription {
                cv: [0u8; 32],
                anchor: [0u8; 32],
                nullifier: [0x11; 32],
                rk: [0u8; 32],
                zkproof: [0u8; 192],
                spend_auth_sig: [0u8; 64],
            }],
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let txs = vec![cb1, spend_tx];
        let mut combined = [0u8; 64];
        combined[..32].copy_from_slice(&txs[0].txid().expect("txid0"));
        combined[32..].copy_from_slice(&txs[1].txid().expect("txid1"));
        let merkle = fluxd_primitives::hash::sha256d(&combined);
        let time1 = genesis.header.time + 150;
        let bits1 = cs
            .next_work_required_bits(&hash0, 1, time1 as i64, &params.consensus)
            .expect("bits1");
        let block1 = Block {
            header: BlockHeader {
                version: 4,
                prev_block: hash0,
                merkle_root: merkle,
                final_sapling_root: crate::shielded::sapling_empty_root_hash(),
                time: time1,
                bits: bits1,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            },
            transactions: txs,
        };
        let raw1 = block1.consensus_encode().expect("raw1");
        let mut hb1 = WriteBatch::new();
        cs.insert_headers_batch_with_pow(
            std::slice::from_ref(&block1.header),
            &params.consensus,
            &mut hb1,
            false,
        )
        .expect("hdr1");
        cs.commit_batch(hb1).expect("commit hdr1");

        let err = cs
            .connect_block(
                &block1,
                1,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&raw1),
                None,
            )
            .expect_err("negative shielded value pool must fail");
        assert!(
            matches!(
                err,
                ChainStateError::Validation(ValidationError::InvalidBlock(
                    "negative shielded value pool"
                ))
            ),
            "expected Validation::InvalidBlock(\"negative shielded value pool\"), got {err:?}"
        );
        assert_eq!(err.failure_class(), BlockFailureClass::ConsensusInvalid);
    }
}
