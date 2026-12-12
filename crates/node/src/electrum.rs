//! Built-in Electrum 1.4 JSON-RPC TCP server and Esplora-compatible REST API.
//!
//! Provides zero-dependency light-wallet connectivity directly from `fluxd-rust`:
//! - Electrum Protocol 1.4 over newline-delimited JSON-RPC 2.0 TCP (`--electrum-addr`)
//! - Esplora-compatible REST API mounted under `/esplora/...` on the dashboard
//!   and optionally standalone (`--esplora-addr`)

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use fluxd_chainstate::index_readiness::SecondaryIndex;
use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::utxo::UtxoEntry;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::money::COIN;
use fluxd_consensus::params::{ChainParams, Network};
use fluxd_consensus::Hash256;
use fluxd_primitives::address::{address_to_script_pubkey, script_pubkey_to_address};
use fluxd_primitives::block::{Block, BlockHeader};
use fluxd_primitives::hash::{sha256, sha256d_chunks};
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::Transaction;
use fluxd_script::standard::{classify_script_pubkey, ScriptType};
use fluxd_storage::{KeyValueStore, StoreError};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch, Semaphore};

use crate::fee_estimator::FeeEstimator;
use crate::mempool::{Mempool, MempoolPolicy};
use crate::rpc;
use crate::stats::{hash256_to_hex, MempoolMetrics};

pub const ELECTRUM_PROTOCOL_VERSION: &str = "1.4";
pub const ELECTRUM_SERVER_VERSION: &str = concat!("fluxd-rust ", env!("CARGO_PKG_VERSION"));

pub const MAX_ELECTRUM_LINE_BYTES: usize = 256 * 1024;
pub const MAX_ELECTRUM_BATCH_SIZE: usize = 64;
pub const MAX_ELECTRUM_CONNECTIONS: usize = 128;
pub const MAX_ELECTRUM_CONNS_PER_IP: usize = 8;
pub const ELECTRUM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
pub const ELECTRUM_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_SCRIPTHASH_SUBSCRIPTIONS_PER_CONN: usize = 2048;
pub const MAX_SCRIPTHASH_HISTORY_ITEMS: usize = 2_000;
pub const MAX_SCRIPTHASH_UTXOS: usize = 2_000;
pub(crate) const MAX_SCRIPTHASH_DELTA_SCAN: usize = MAX_SCRIPTHASH_HISTORY_ITEMS * 16;
const MAX_SUBSCRIPTION_RECOMPUTES_PER_TICK: usize = 128;
pub const ELECTRUM_SUBSCRIPTION_DEBOUNCE: Duration = Duration::from_millis(200);
pub const ELECTRUM_CONN_COST_BUCKET_MAX: f64 = 200.0;
pub const ELECTRUM_CONN_COST_REFILL_PER_SEC: f64 = 40.0;
pub const ELECTRUM_IP_COST_BUCKET_MAX: f64 = 400.0;
pub const ELECTRUM_IP_COST_REFILL_PER_SEC: f64 = 80.0;
pub const ESPLORA_IP_COST_BUCKET_MAX: f64 = 300.0;
pub const ESPLORA_IP_COST_REFILL_PER_SEC: f64 = 60.0;
const MAX_TRACKED_RATE_LIMIT_IPS: usize = 4_096;
const RATE_LIMIT_IDLE_EVICT_SECS: u64 = 60;
const MAX_PENDING_SUBSCRIPTION_TXS: usize = 256;
const MAX_PENDING_SUBSCRIPTION_BLOCKS: usize = 32;

pub const MAX_BLOCK_HEADERS_COUNT: usize = 2016;
pub const MAX_BLOCK_HEADERS_RAW_BYTES: usize = 256 * 1024;
pub const MAX_ELECTRUM_BATCH_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_HEADER_CP_HEIGHT: i32 = 100_000;
pub const HEADER_CP_CACHE_MAX_ENTRIES: usize = 16;
pub const HEADER_CP_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_CONCURRENT_CP_TREE_BUILDS: usize = 2;
const HEADER_CP_BUILD_BUDGET_MAX: f64 = 400_000.0;
const HEADER_CP_BUILD_BUDGET_REFILL_PER_SEC: f64 = 100_000.0;
const TOUCHED_SCRIPTHASH_CACHE_CAPACITY: usize = 64;

pub const MAX_ESPLORA_HEADER_BYTES: usize = 8192;
pub const MAX_ESPLORA_TX_BODY_BYTES: usize = 512 * 1024;
pub const MAX_ESPLORA_CONNECTIONS: usize = 64;
pub const MAX_ESPLORA_CONNS_PER_IP: usize = 16;
pub const ESPLORA_IO_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_ESPLORA_ADDRESS_CONFIRMED_TXS: usize = 25;
pub const MAX_ESPLORA_ADDRESS_MEMPOOL_TXS: usize = 50;
pub const MAX_ESPLORA_TX_BLOCK_READS: usize = 16;
pub const MAX_ESPLORA_ADDRESS_TXS_BLOCK_READS: usize = 32;
const MAX_FEE_HISTOGRAM_BINS: usize = 64;
const MAX_PREVOUT_LOOKUPS_PER_TX: usize = 256;

const JSONRPC_PARSE_ERROR: i64 = -32700;
const JSONRPC_INVALID_REQUEST: i64 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
const JSONRPC_INVALID_PARAMS: i64 = -32602;
const JSONRPC_INTERNAL_ERROR: i64 = -32603;
const ELECTRUM_SERVER_ERROR: i64 = 1;

/// Cached Bitcoin/Flux header merkle tree levels for Electrum `cp_height` proofs.
struct CachedHeaderMerkleTree {
    levels: Vec<Vec<Hash256>>,
    approx_bytes: usize,
}

impl CachedHeaderMerkleTree {
    fn build(hashes: &[Hash256]) -> Self {
        if hashes.is_empty() {
            return Self {
                levels: Vec::new(),
                approx_bytes: 0,
            };
        }
        let mut levels: Vec<Vec<Hash256>> = Vec::new();
        let mut current = hashes.to_vec();
        let mut total_hashes = current.len();
        levels.push(current.clone());
        while current.len() > 1 {
            let mut next = Vec::with_capacity(current.len().div_ceil(2));
            let mut i = 0;
            while i < current.len() {
                let left = current[i];
                let right = if i + 1 < current.len() {
                    current[i + 1]
                } else {
                    left
                };
                next.push(sha256d_chunks(&[&left, &right]));
                i += 2;
            }
            total_hashes = total_hashes.saturating_add(next.len());
            levels.push(next.clone());
            current = next;
        }
        Self {
            levels,
            approx_bytes: total_hashes.saturating_mul(32),
        }
    }

    fn branch_and_root(&self, pos: usize) -> Option<(Vec<Hash256>, Hash256)> {
        if self.levels.is_empty() || pos >= self.levels[0].len() {
            return None;
        }
        let mut idx = pos;
        let mut branch = Vec::with_capacity(self.levels.len().saturating_sub(1));
        for level in &self.levels[..self.levels.len() - 1] {
            let sibling_idx = idx ^ 1;
            let sibling = if sibling_idx < level.len() {
                level[sibling_idx]
            } else {
                level[idx]
            };
            branch.push(sibling);
            idx /= 2;
        }
        let root = self.levels.last()?[0];
        Some((branch, root))
    }
}

struct InFlightCpBuild {
    result: Mutex<Option<Result<Arc<CachedHeaderMerkleTree>, String>>>,
    done_cv: Condvar,
}

impl InFlightCpBuild {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            done_cv: Condvar::new(),
        }
    }

    fn complete(&self, res: Result<Arc<CachedHeaderMerkleTree>, String>) {
        if let Ok(mut guard) = self.result.lock() {
            if guard.is_none() {
                *guard = Some(res);
                self.done_cv.notify_all();
            }
        }
    }

    fn wait(&self) -> Result<Arc<CachedHeaderMerkleTree>, String> {
        let mut guard = self
            .result
            .lock()
            .map_err(|_| "header checkpoint in-flight lock poisoned".to_string())?;
        while guard.is_none() {
            guard = self
                .done_cv
                .wait(guard)
                .map_err(|_| "header checkpoint in-flight wait poisoned".to_string())?;
        }
        guard
            .clone()
            .unwrap_or_else(|| Err("header checkpoint build missing result".to_string()))
    }
}

struct HeaderCheckpointCacheInner {
    entries: HashMap<(i32, Hash256), (u64, Arc<CachedHeaderMerkleTree>)>,
    in_flight: HashMap<(i32, Hash256), Arc<InFlightCpBuild>>,
    active_builds: usize,
    build_budget: CostBucket,
    total_bytes: usize,
    clock: u64,
    #[cfg(test)]
    hits: u64,
    #[cfg(test)]
    misses: u64,
    #[cfg(test)]
    builds: u64,
}

impl Default for HeaderCheckpointCacheInner {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            in_flight: HashMap::new(),
            active_builds: 0,
            build_budget: CostBucket::new_at(
                HEADER_CP_BUILD_BUDGET_MAX,
                HEADER_CP_BUILD_BUDGET_REFILL_PER_SEC,
                Instant::now(),
            ),
            total_bytes: 0,
            clock: 0,
            #[cfg(test)]
            hits: 0,
            #[cfg(test)]
            misses: 0,
            #[cfg(test)]
            builds: 0,
        }
    }
}

enum CpCacheLookup {
    Hit(Arc<CachedHeaderMerkleTree>),
    Wait(Arc<InFlightCpBuild>),
    Build(Arc<InFlightCpBuild>),
}

struct CpBuildGuard<'a> {
    cache: &'a HeaderCheckpointCache,
    key: (i32, Hash256),
    flight: Arc<InFlightCpBuild>,
    completed: bool,
}

impl<'a> CpBuildGuard<'a> {
    fn finish(mut self, res: Result<Arc<CachedHeaderMerkleTree>, String>) {
        self.flight.complete(res);
        self.completed = true;
    }
}

impl Drop for CpBuildGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.flight
                .complete(Err("header checkpoint build aborted".to_string()));
        }
        if let Ok(mut guard) = self.cache.inner.lock() {
            guard.in_flight.remove(&self.key);
            guard.active_builds = guard.active_builds.saturating_sub(1);
            self.cache.slot_cv.notify_all();
        }
    }
}

/// Bounded LRU cache for Electrum `cp_height` header merkle trees, keyed by
/// `(cp_height, tip_hash)` so tip changes and reorgs invalidate stale entries automatically.
/// Deduplicates concurrent builds of the same key (single-flight) and bounds concurrent and
/// sustained uncached tree builds so cycling `cp_height` cannot thrash the cache or blocking pool.
pub struct HeaderCheckpointCache {
    max_entries: usize,
    max_bytes: usize,
    max_concurrent_builds: usize,
    inner: Mutex<HeaderCheckpointCacheInner>,
    slot_cv: Condvar,
}

impl Default for HeaderCheckpointCache {
    fn default() -> Self {
        Self::new(HEADER_CP_CACHE_MAX_ENTRIES, HEADER_CP_CACHE_MAX_BYTES)
    }
}

impl HeaderCheckpointCache {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self::new_with_limits(
            max_entries,
            max_bytes,
            MAX_CONCURRENT_CP_TREE_BUILDS,
            HEADER_CP_BUILD_BUDGET_MAX,
            HEADER_CP_BUILD_BUDGET_REFILL_PER_SEC,
        )
    }

    pub(crate) fn new_with_limits(
        max_entries: usize,
        max_bytes: usize,
        max_concurrent_builds: usize,
        build_budget_max: f64,
        build_budget_refill_per_sec: f64,
    ) -> Self {
        let inner = HeaderCheckpointCacheInner {
            build_budget: CostBucket::new_at(
                build_budget_max,
                build_budget_refill_per_sec,
                Instant::now(),
            ),
            ..Default::default()
        };
        Self {
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(32),
            max_concurrent_builds: max_concurrent_builds.max(1),
            inner: Mutex::new(inner),
            slot_cv: Condvar::new(),
        }
    }

    #[cfg(test)]
    fn get(&self, cp_height: i32, tip_hash: Hash256) -> Option<Arc<CachedHeaderMerkleTree>> {
        let mut guard = self.inner.lock().ok()?;
        let key = (cp_height, tip_hash);
        if guard.entries.contains_key(&key) {
            guard.clock = guard.clock.saturating_add(1);
            let tick = guard.clock;
            #[cfg(test)]
            {
                guard.hits = guard.hits.saturating_add(1);
            }
            if let Some((last_used, tree)) = guard.entries.get_mut(&key) {
                *last_used = tick;
                return Some(Arc::clone(tree));
            }
        }
        #[cfg(test)]
        {
            guard.misses = guard.misses.saturating_add(1);
        }
        None
    }

    fn acquire_or_wait(
        &self,
        cp_height: i32,
        tip_hash: Hash256,
    ) -> Result<CpCacheLookup, QueryError> {
        let key = (cp_height, tip_hash);
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| QueryError::Internal("header cp cache lock poisoned".to_string()))?;
        loop {
            if guard.entries.contains_key(&key) {
                guard.clock = guard.clock.saturating_add(1);
                let tick = guard.clock;
                #[cfg(test)]
                {
                    guard.hits = guard.hits.saturating_add(1);
                }
                if let Some((last_used, tree)) = guard.entries.get_mut(&key) {
                    *last_used = tick;
                    return Ok(CpCacheLookup::Hit(Arc::clone(tree)));
                }
            }
            if let Some(existing) = guard.in_flight.get(&key) {
                return Ok(CpCacheLookup::Wait(Arc::clone(existing)));
            }
            if guard.active_builds < self.max_concurrent_builds {
                let build_cost = (cp_height.max(0) as f64) + 1.0;
                if !guard
                    .build_budget
                    .try_consume_at(build_cost, Instant::now())
                {
                    return Err(QueryError::LimitExceeded(
                        "header checkpoint proof rate limit exceeded; retry shortly".to_string(),
                    ));
                }
                #[cfg(test)]
                {
                    guard.misses = guard.misses.saturating_add(1);
                    guard.builds = guard.builds.saturating_add(1);
                }
                let flight = Arc::new(InFlightCpBuild::new());
                guard.active_builds += 1;
                guard.in_flight.insert(key, Arc::clone(&flight));
                return Ok(CpCacheLookup::Build(flight));
            }
            guard = self
                .slot_cv
                .wait(guard)
                .map_err(|_| QueryError::Internal("header cp slot wait poisoned".to_string()))?;
        }
    }

    fn insert(&self, cp_height: i32, tip_hash: Hash256, tree: Arc<CachedHeaderMerkleTree>) {
        if tree.approx_bytes > self.max_bytes {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let key = (cp_height, tip_hash);
        if let Some((_, existing)) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(existing.approx_bytes);
        }
        while guard.entries.len() >= self.max_entries
            || guard.total_bytes.saturating_add(tree.approx_bytes) > self.max_bytes
        {
            let Some(oldest_key) = guard
                .entries
                .iter()
                .min_by_key(|(_, (last_used, _))| *last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some((_, evicted)) = guard.entries.remove(&oldest_key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(evicted.approx_bytes);
            }
        }
        guard.clock = guard.clock.saturating_add(1);
        let tick = guard.clock;
        guard.total_bytes = guard.total_bytes.saturating_add(tree.approx_bytes);
        guard.entries.insert(key, (tick, tree));
    }

    #[cfg(test)]
    fn stats(&self) -> (u64, u64, usize) {
        let guard = self.inner.lock().expect("header cp cache lock");
        (guard.hits, guard.misses, guard.entries.len())
    }

    #[cfg(test)]
    fn build_count(&self) -> u64 {
        let guard = self.inner.lock().expect("header cp cache lock");
        guard.builds
    }
}

#[derive(Default)]
struct TouchedLruInner {
    entries: HashMap<Hash256, (u64, Arc<HashSet<[u8; 32]>>)>,
    clock: u64,
}

impl TouchedLruInner {
    fn get(&mut self, key: &Hash256) -> Option<Arc<HashSet<[u8; 32]>>> {
        if self.entries.contains_key(key) {
            self.clock = self.clock.saturating_add(1);
            let tick = self.clock;
            if let Some((last_used, set)) = self.entries.get_mut(key) {
                *last_used = tick;
                return Some(Arc::clone(set));
            }
        }
        None
    }

    fn insert(&mut self, key: Hash256, set: Arc<HashSet<[u8; 32]>>, cap: usize) {
        if !self.entries.contains_key(&key) && self.entries.len() >= cap {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (last_used, _))| *last_used)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&oldest);
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(key, (self.clock, set));
    }
}

/// Shared bounded cache of touched scripthashes for recently announced transactions and blocks
/// so many Electrum connections do not redundantly decode the same block or query the same UTXOs.
pub struct TouchedScripthashCache {
    capacity: usize,
    tx_touched: Mutex<TouchedLruInner>,
    block_touched: Mutex<TouchedLruInner>,
}

impl Default for TouchedScripthashCache {
    fn default() -> Self {
        Self::new(TOUCHED_SCRIPTHASH_CACHE_CAPACITY)
    }
}

impl TouchedScripthashCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            tx_touched: Mutex::new(TouchedLruInner::default()),
            block_touched: Mutex::new(TouchedLruInner::default()),
        }
    }

    fn get_tx(&self, txid: &Hash256) -> Option<Arc<HashSet<[u8; 32]>>> {
        self.tx_touched.lock().ok()?.get(txid)
    }

    fn insert_tx(&self, txid: Hash256, set: Arc<HashSet<[u8; 32]>>) {
        if let Ok(mut guard) = self.tx_touched.lock() {
            guard.insert(txid, set, self.capacity);
        }
    }

    fn get_block(&self, block_hash: &Hash256) -> Option<Arc<HashSet<[u8; 32]>>> {
        self.block_touched.lock().ok()?.get(block_hash)
    }

    fn insert_block(&self, block_hash: Hash256, set: Arc<HashSet<[u8; 32]>>) {
        if let Ok(mut guard) = self.block_touched.lock() {
            guard.insert(block_hash, set, self.capacity);
        }
    }
}

/// Canonicalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to their plain IPv4 form
/// so dual-stack sockets cannot evade per-IP connection or rate limits.
pub(crate) fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Maps client IPs into rate-limit / connection-cap bucket keys:
/// - IPv4 and IPv4-mapped IPv6 (`::ffff:a.b.c.d`) -> exact IPv4 address
/// - IPv6 loopback (`::1`) -> exact `::1`
/// - Remote IPv6 -> `/64` prefix (`a:b:c:d::`) so a single `/64` allocation cannot
///   evade per-IP connection caps or token buckets by rotating interface IDs.
pub(crate) fn rate_limit_ip_key(ip: IpAddr) -> IpAddr {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => {
            if v6.is_loopback() {
                IpAddr::V6(v6)
            } else {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        }
    }
}

pub(crate) struct PerIpConnTracker {
    max_per_ip: usize,
    counts: Mutex<HashMap<IpAddr, usize>>,
}

impl PerIpConnTracker {
    pub(crate) fn new(max_per_ip: usize) -> Self {
        Self {
            max_per_ip: max_per_ip.max(1),
            counts: Mutex::new(HashMap::new()),
        }
    }
}

pub(crate) struct PerIpConnPermit {
    ip: IpAddr,
    tracker: Arc<PerIpConnTracker>,
}

impl PerIpConnPermit {
    pub(crate) fn try_acquire(tracker: Arc<PerIpConnTracker>, ip: IpAddr) -> Option<Self> {
        let key = rate_limit_ip_key(ip);
        let mut guard = tracker.counts.lock().ok()?;
        let count = guard.entry(key).or_insert(0);
        if *count >= tracker.max_per_ip {
            return None;
        }
        *count += 1;
        drop(guard);
        Some(Self { ip: key, tracker })
    }
}

impl Drop for PerIpConnPermit {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tracker.counts.lock() {
            if let Some(count) = guard.get_mut(&self.ip) {
                if *count <= 1 {
                    guard.remove(&self.ip);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

struct CostBucket {
    tokens: f64,
    last_refill: Instant,
    capacity: f64,
    refill_per_sec: f64,
}

impl CostBucket {
    fn new_at(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            last_refill: now,
            capacity,
            refill_per_sec,
        }
    }

    fn refill_at(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            self.last_refill = now;
        }
    }

    fn can_afford_at(&mut self, cost: f64, now: Instant) -> bool {
        self.refill_at(now);
        self.tokens >= cost
    }

    fn try_consume_at(&mut self, cost: f64, now: Instant) -> bool {
        self.refill_at(now);
        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }

    fn debit_at(&mut self, cost: f64, now: Instant) {
        if cost <= 0.0 {
            return;
        }
        self.refill_at(now);
        self.tokens = (self.tokens - cost).max(-self.capacity);
    }
}

struct PerIpCostState {
    global: CostBucket,
    buckets: HashMap<IpAddr, CostBucket>,
}

pub(crate) struct PerIpCostTracker {
    capacity: f64,
    refill_per_sec: f64,
    state: Mutex<PerIpCostState>,
}

impl PerIpCostTracker {
    pub(crate) fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self::new_with_global(
            capacity,
            refill_per_sec,
            capacity * 16.0,
            refill_per_sec * 16.0,
        )
    }

    pub(crate) fn new_with_global(
        capacity: f64,
        refill_per_sec: f64,
        global_capacity: f64,
        global_refill_per_sec: f64,
    ) -> Self {
        Self {
            capacity,
            refill_per_sec,
            state: Mutex::new(PerIpCostState {
                global: CostBucket::new_at(global_capacity, global_refill_per_sec, Instant::now()),
                buckets: HashMap::new(),
            }),
        }
    }

    pub(crate) fn try_consume_at(&self, ip: IpAddr, cost: f64, now: Instant) -> bool {
        let key = rate_limit_ip_key(ip);
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if !guard.global.can_afford_at(cost, now) {
            return false;
        }
        if !guard.buckets.contains_key(&key) && guard.buckets.len() >= MAX_TRACKED_RATE_LIMIT_IPS {
            guard.buckets.retain(|_, bucket| {
                now.saturating_duration_since(bucket.last_refill)
                    < Duration::from_secs(RATE_LIMIT_IDLE_EVICT_SECS)
            });
            if guard.buckets.len() >= MAX_TRACKED_RATE_LIMIT_IPS {
                if let Some(oldest_ip) = guard
                    .buckets
                    .iter()
                    .min_by_key(|(_, bucket)| bucket.last_refill)
                    .map(|(k, _)| *k)
                {
                    guard.buckets.remove(&oldest_ip);
                }
            }
        }
        let capacity = self.capacity;
        let refill_per_sec = self.refill_per_sec;
        let bucket = guard
            .buckets
            .entry(key)
            .or_insert_with(|| CostBucket::new_at(capacity, refill_per_sec, now));
        if !bucket.can_afford_at(cost, now) {
            return false;
        }
        let _ = bucket.try_consume_at(cost, now);
        let _ = guard.global.try_consume_at(cost, now);
        true
    }

    pub(crate) fn debit_at(&self, ip: IpAddr, cost: f64, now: Instant) {
        if cost <= 0.0 {
            return;
        }
        let key = rate_limit_ip_key(ip);
        let Ok(mut guard) = self.state.lock() else {
            return;
        };
        guard.global.debit_at(cost, now);
        let capacity = self.capacity;
        let refill_per_sec = self.refill_per_sec;
        let bucket = guard
            .buckets
            .entry(key)
            .or_insert_with(|| CostBucket::new_at(capacity, refill_per_sec, now));
        bucket.debit_at(cost, now);
    }
}

fn consume_request_cost(
    conn_bucket: &mut CostBucket,
    ip_tracker: &PerIpCostTracker,
    client_ip: IpAddr,
    cost: f64,
) -> bool {
    let now = Instant::now();
    if !conn_bucket.can_afford_at(cost, now) {
        return false;
    }
    if !ip_tracker.try_consume_at(client_ip, cost, now) {
        return false;
    }
    conn_bucket.try_consume_at(cost, now)
}

fn response_byte_cost(response_bytes: usize) -> f64 {
    if response_bytes <= 4096 {
        0.0
    } else {
        ((response_bytes - 4096) as f64) / 8192.0
    }
}

fn charge_response_byte_cost(
    conn_bucket: &mut CostBucket,
    ip_tracker: &PerIpCostTracker,
    client_ip: IpAddr,
    response_bytes: usize,
) {
    let extra = response_byte_cost(response_bytes);
    if extra > 0.0 {
        let now = Instant::now();
        conn_bucket.debit_at(extra, now);
        ip_tracker.debit_at(client_ip, extra, now);
    }
}

fn cp_height_extra_cost(cp_height: i64) -> f64 {
    if cp_height <= 0 {
        0.0
    } else {
        let bounded = cp_height.min(i64::from(MAX_HEADER_CP_HEIGHT));
        10.0 + ((bounded as f64) / 2000.0).ceil()
    }
}

fn electrum_method_cost(method: &str, params: &[Value]) -> f64 {
    match method {
        "server.ping"
        | "server.version"
        | "server.banner"
        | "server.donation_address"
        | "server.features"
        | "blockchain.relayfee"
        | "blockchain.scripthash.unsubscribe" => 1.0,
        "blockchain.headers.subscribe" | "blockchain.estimatefee" => 2.0,
        "blockchain.block.header" => {
            let cp = params.get(1).and_then(Value::as_i64).unwrap_or(0);
            if cp > 0 {
                2.0 + cp_height_extra_cost(cp)
            } else {
                2.0
            }
        }
        "blockchain.block.headers" => {
            let count = params
                .get(1)
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(MAX_BLOCK_HEADERS_COUNT as u64);
            let cp = params.get(2).and_then(Value::as_i64).unwrap_or(0);
            let base = 3.0 + (count as f64 / 200.0).ceil();
            base + cp_height_extra_cost(cp)
        }
        "blockchain.transaction.get" => {
            let verbose = params.get(1).and_then(Value::as_bool).unwrap_or(false);
            if verbose {
                5.0
            } else {
                2.0
            }
        }
        "blockchain.transaction.get_merkle"
        | "blockchain.scripthash.get_balance"
        | "blockchain.scripthash.listunspent"
        | "blockchain.scripthash.get_history"
        | "blockchain.scripthash.subscribe"
        | "mempool.get_fee_histogram" => 5.0,
        "blockchain.transaction.broadcast" => 10.0,
        _ => 1.0,
    }
}

pub(crate) fn esplora_route_cost(method: &str, path: &str) -> f64 {
    if method.eq_ignore_ascii_case("POST") {
        return 10.0;
    }
    if (path.contains("/address/") || path.contains("/scripthash/")) && path.contains("/txs") {
        25.0
    } else if path.contains("/address/") || path.contains("/scripthash/") {
        5.0
    } else if path.contains("/tx/") && !path.ends_with("/hex") && !path.ends_with("/status") {
        8.0
    } else if path.contains("/tx/") || path.contains("/block/") || path.contains("/mempool") {
        3.0
    } else {
        1.0
    }
}

/// Shared node context used by both the Electrum TCP server and the Esplora REST API.
pub struct ElectrumContext<S> {
    pub chainstate: Arc<ChainState<S>>,
    pub mempool: Arc<Mutex<Mempool>>,
    pub mempool_policy: Arc<MempoolPolicy>,
    pub mempool_metrics: Arc<MempoolMetrics>,
    pub fee_estimator: Arc<Mutex<FeeEstimator>>,
    pub mempool_flags: ValidationFlags,
    pub chain_params: Arc<ChainParams>,
    pub tx_announce: broadcast::Sender<Hash256>,
    pub block_announce: broadcast::Sender<Hash256>,
    pub header_cp_cache: Arc<HeaderCheckpointCache>,
    pub touched_cache: Arc<TouchedScripthashCache>,
}

/// HTTP response returned by [`handle_esplora_route`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EsploraResponse {
    pub status: &'static str,
    pub content_type: &'static str,
    pub body: String,
}

impl EsploraResponse {
    fn ok_text(body: impl Into<String>) -> Self {
        Self {
            status: "200 OK",
            content_type: "text/plain; charset=utf-8",
            body: body.into(),
        }
    }

    fn ok_json(value: &Value) -> Self {
        match serde_json::to_string(value) {
            Ok(body) => Self {
                status: "200 OK",
                content_type: "application/json",
                body,
            },
            Err(err) => Self::internal_error(format!("json encode failed: {err}")),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: "400 Bad Request",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: "404 Not Found",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    fn method_not_allowed(message: impl Into<String>) -> Self {
        Self {
            status: "405 Method Not Allowed",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    fn payload_too_large(message: impl Into<String>) -> Self {
        Self {
            status: "413 Payload Too Large",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    fn too_many_requests(message: impl Into<String>) -> Self {
        Self {
            status: "429 Too Many Requests",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    fn service_unavailable(message: impl Into<String>) -> Self {
        Self {
            status: "503 Service Unavailable",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }

    fn internal_error(message: impl Into<String>) -> Self {
        Self {
            status: "500 Internal Server Error",
            content_type: "text/plain; charset=utf-8",
            body: message.into(),
        }
    }
}

/// Returns a warning string if a light-wallet service is bound to a non-loopback address
/// while `--tor` privacy mode is active.
pub fn non_loopback_tor_warning(service: &str, addr: SocketAddr, tor_mode: bool) -> Option<String> {
    if !tor_mode || addr.ip().is_loopback() {
        return None;
    }
    Some(format!(
        "Warning: {service} is bound to non-loopback address {addr} while --tor/--proxy privacy mode is active; bind to 127.0.0.1 to avoid exposing light-wallet queries on clearnet"
    ))
}

/// Enforces loopback-only binds for unauthenticated HTTP/light-wallet services (`--dashboard-addr`,
/// `--electrum-addr`, `--esplora-addr`) while `--tor` or `--proxy` privacy mode is active, unless
/// `allow_non_loopback` (`--allow-non-loopback-in-tor`) is explicitly set.
pub fn validate_tor_service_bind(
    service: &str,
    addr: SocketAddr,
    privacy_mode: bool,
    allow_non_loopback: bool,
) -> Result<Option<String>, String> {
    if !privacy_mode || addr.ip().is_loopback() {
        return Ok(None);
    }
    if allow_non_loopback {
        return Ok(Some(format!(
            "Warning: {service} is bound to non-loopback address {addr} while --tor/--proxy privacy mode is active (--allow-non-loopback-in-tor override enabled); clearnet observers may correlate traffic"
        )));
    }
    Err(format!(
        "Refusing to bind {service} to non-loopback address {addr} while --tor/--proxy privacy mode is active; \
         bind to 127.0.0.1 / [::1] or pass --allow-non-loopback-in-tor (allownonloopbackintor=1) to explicitly override"
    ))
}

/// Computes the Electrum 1.4 scripthash for a raw `scriptPubKey`:
/// SHA-256 of the raw script bytes, byte-reversed so direct hex encoding yields the
/// canonical lowercase 64-character Electrum scripthash string.
pub fn scripthash_from_script_pubkey(script: &[u8]) -> [u8; 32] {
    let mut hash = sha256(script);
    hash.reverse();
    hash
}

/// Computes the lowercase 64-character Electrum scripthash hex string for `script`.
pub fn scripthash_hex_from_script_pubkey(script: &[u8]) -> String {
    encode_hex(&scripthash_from_script_pubkey(script))
}

/// Converts an Electrum wire-order scripthash (`reversed(sha256(spk))`) back into the
/// internal `sha256(spk)` key used by `Column::AddressOutpoint` and `Column::AddressDelta`.
fn index_key_from_scripthash(scripthash: &[u8; 32]) -> Hash256 {
    let mut key = *scripthash;
    key.reverse();
    key
}

/// Parses a strict 64-hex-character Electrum scripthash into its 32-byte representation.
pub fn parse_electrum_scripthash(input: &str) -> Result<[u8; 32], String> {
    let bytes = decode_strict_32_hex(input).ok_or_else(|| "invalid scripthash".to_string())?;
    Ok(bytes)
}

/// Parses a strict 64-hex-character big-endian display hash (txid/block hash) into
/// internal little-endian `Hash256`.
pub fn parse_strict_hash256(input: &str) -> Result<Hash256, String> {
    let mut bytes = decode_strict_32_hex(input).ok_or_else(|| "invalid hash".to_string())?;
    bytes.reverse();
    Ok(bytes)
}

fn decode_strict_32_hex(input: &str) -> Option<[u8; 32]> {
    if input.len() != 64 || !input.is_ascii() {
        return None;
    }
    let raw = input.as_bytes();
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(raw[idx * 2])?;
        let lo = hex_nibble(raw[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim();
    if trimmed.is_empty() || !trimmed.len().is_multiple_of(2) || !trimmed.is_ascii() {
        return None;
    }
    let raw = trimmed.as_bytes();
    let mut out = Vec::with_capacity(raw.len() / 2);
    for &[hi_b, lo_b] in raw.as_chunks::<2>().0 {
        let hi = hex_nibble(hi_b)?;
        let lo = hex_nibble(lo_b)?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// Computes the Bitcoin/Flux SHA-256d merkle proof branch and root for leaf index `pos`.
pub fn compute_merkle_branch(hashes: &[Hash256], pos: usize) -> Option<(Vec<Hash256>, Hash256)> {
    if hashes.is_empty() || pos >= hashes.len() {
        return None;
    }
    let mut level = hashes.to_vec();
    let mut idx = pos;
    let mut branch = Vec::new();
    while level.len() > 1 {
        if !level.len().is_multiple_of(2) {
            if let Some(&last) = level.last() {
                level.push(last);
            }
        }
        branch.push(level[idx ^ 1]);
        let mut next = Vec::with_capacity(level.len() / 2);
        for [left, right] in level.as_chunks::<2>().0 {
            next.push(sha256d_chunks(&[left, right]));
        }
        level = next;
        idx /= 2;
    }
    Some((branch, level[0]))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HistoryItem {
    tx_hash: String,
    height: i64,
    fee: Option<i64>,
}

/// Computes the deterministic Electrum 1.4 status hash for a scripthash history.
///
/// Per the Electrum 1.4 specification, entries are formatted as `"<tx_hash>:<height>:"`,
/// concatenated in canonical history order (confirmed ascending, then unconfirmed), and
/// hashed with SHA-256 expressed in standard (non-reversed) lowercase hex.
fn compute_scripthash_status(history: &[HistoryItem]) -> Option<String> {
    if history.is_empty() {
        return None;
    }
    let mut payload = String::with_capacity(history.len() * 72);
    for item in history {
        payload.push_str(&item.tx_hash);
        payload.push(':');
        payload.push_str(&item.height.to_string());
        payload.push(':');
    }
    let digest = sha256(payload.as_bytes());
    Some(encode_hex(&digest))
}

/// Computes the mempool fee-rate histogram as `[[feerate_sat_vb, vsize], ...]`
/// sorted by fee rate descending (highest fee rate first).
pub fn compute_fee_histogram(mempool: &Mempool) -> Vec<(f64, u64)> {
    let mut buckets: BTreeMap<u64, u64> = BTreeMap::new();
    for entry in mempool.entries() {
        let vsize = entry.size().max(1) as u64;
        let fee = entry.modified_fee().max(0) as f64;
        let rate = fee / (vsize as f64);
        // Quantize to 0.1 sat/vB up to 10 sat/vB, and 1 sat/vB above that.
        let key_tenths = if rate <= 0.0 {
            0u64
        } else if rate < 10.0 {
            (rate * 10.0).round() as u64
        } else {
            (rate.round() as u64).saturating_mul(10)
        };
        let slot = buckets.entry(key_tenths).or_insert(0);
        *slot = slot.saturating_add(vsize);
    }

    let mut bins: Vec<(f64, u64)> = buckets
        .into_iter()
        .rev()
        .map(|(tenths, vsize)| ((tenths as f64) / 10.0, vsize))
        .collect();

    if bins.len() > MAX_FEE_HISTOGRAM_BINS {
        let mut merged: Vec<(f64, u64)> = Vec::with_capacity(MAX_FEE_HISTOGRAM_BINS);
        let group_size = bins.len().div_ceil(MAX_FEE_HISTOGRAM_BINS);
        for chunk in bins.chunks(group_size) {
            let rate = chunk[0].0;
            let total_vsize: u64 = chunk.iter().map(|(_, v)| *v).sum();
            merged.push((rate, total_vsize));
        }
        bins = merged;
    }

    bins
}

#[derive(Debug)]
enum QueryError {
    InvalidParams(String),
    NotFound(String),
    IndexDisabled(String),
    LimitExceeded(String),
    BroadcastRejected(String),
    Internal(String),
}

impl QueryError {
    fn to_electrum_error(&self) -> (i64, String) {
        match self {
            QueryError::InvalidParams(msg) => (JSONRPC_INVALID_PARAMS, msg.clone()),
            QueryError::NotFound(msg)
            | QueryError::IndexDisabled(msg)
            | QueryError::LimitExceeded(msg)
            | QueryError::BroadcastRejected(msg) => (ELECTRUM_SERVER_ERROR, msg.clone()),
            QueryError::Internal(msg) => (JSONRPC_INTERNAL_ERROR, msg.clone()),
        }
    }

    fn to_esplora_response(&self) -> EsploraResponse {
        match self {
            QueryError::InvalidParams(msg) | QueryError::BroadcastRejected(msg) => {
                EsploraResponse::bad_request(msg.clone())
            }
            QueryError::NotFound(msg) => EsploraResponse::not_found(msg.clone()),
            QueryError::IndexDisabled(msg) => EsploraResponse::service_unavailable(msg.clone()),
            QueryError::LimitExceeded(msg) => EsploraResponse::payload_too_large(msg.clone()),
            QueryError::Internal(msg) => EsploraResponse::internal_error(msg.clone()),
        }
    }
}

#[derive(Clone, Debug)]
struct ScripthashUtxo {
    txid: Hash256,
    vout: u32,
    height: u32,
    value: i64,
    confirmed: bool,
}

#[derive(Clone, Debug, Default)]
struct AddressStats {
    funded_txo_count: u64,
    funded_txo_sum: i64,
    spent_txo_count: u64,
    spent_txo_sum: i64,
    tx_count: u64,
}

#[derive(Clone, Debug)]
struct MempoolScripthashView {
    confirmed_spent: HashSet<OutPoint>,
    unconfirmed_utxos: Vec<ScripthashUtxo>,
    unconfirmed_balance: i64,
    mempool_stats: AddressStats,
    /// `(txid, height (0 or -1), fee, entry_time)` for every mempool tx touching the scripthash.
    mempool_txs: Vec<(Hash256, i64, i64, u64)>,
}

fn require_address_index<S: KeyValueStore>(chainstate: &ChainState<S>) -> Result<(), QueryError> {
    if !chainstate.index_ready(SecondaryIndex::Address) {
        return Err(QueryError::IndexDisabled(
            "addressindex unavailable. Enable --addressindex and rebuild missing history with --reindex-txindex --reindex-addressindex."
                .to_string(),
        ));
    }
    Ok(())
}

fn load_header_bytes<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    hash: &Hash256,
) -> Result<Option<Vec<u8>>, QueryError> {
    if let Some(bytes) = chainstate
        .block_header_bytes(hash)
        .map_err(|err| QueryError::Internal(err.to_string()))?
    {
        return Ok(Some(bytes));
    }
    let Some(loc) = chainstate
        .block_location(hash)
        .map_err(|err| QueryError::Internal(err.to_string()))?
    else {
        return Ok(None);
    };
    let block_bytes = chainstate
        .read_block(loc)
        .map_err(|err| QueryError::Internal(err.to_string()))?;
    let header = BlockHeader::consensus_decode_prefix(&block_bytes)
        .map_err(|err| QueryError::Internal(format!("header decode failed: {err}")))?;
    Ok(Some(header.consensus_encode()))
}

fn best_tip_header<S: KeyValueStore>(
    chainstate: &ChainState<S>,
) -> Result<(i32, Hash256, Vec<u8>), QueryError> {
    let tip = chainstate
        .best_block()
        .map_err(|err| QueryError::Internal(err.to_string()))?
        .ok_or_else(|| QueryError::NotFound("no best block available".to_string()))?;
    let header_bytes = load_header_bytes(chainstate, &tip.hash)?
        .ok_or_else(|| QueryError::NotFound("best block header not available".to_string()))?;
    Ok((tip.height, tip.hash, header_bytes))
}

fn collect_confirmed_utxos<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    scripthash: &[u8; 32],
) -> Result<HashMap<OutPoint, UtxoEntry>, QueryError> {
    require_address_index(chainstate)?;
    let index_key = index_key_from_scripthash(scripthash);
    let mut map = HashMap::new();
    let mut visited_outpoints = 0usize;
    let mut limit_exceeded = false;
    let mut lookup_err: Option<String> = None;

    let mut visitor = |outpoint: OutPoint| -> Result<(), StoreError> {
        visited_outpoints = visited_outpoints.saturating_add(1);
        if visited_outpoints > MAX_SCRIPTHASH_UTXOS {
            limit_exceeded = true;
            return Err(StoreError::Backend(String::new()));
        }
        match chainstate.utxo_entry(&outpoint) {
            Ok(Some(entry)) => {
                map.insert(outpoint, entry);
                Ok(())
            }
            Ok(None) => Ok(()),
            Err(err) => {
                lookup_err = Some(err.to_string());
                Err(StoreError::Backend(String::new()))
            }
        }
    };

    let scan_res = chainstate.for_each_address_outpoint_by_script_hash(&index_key, &mut visitor);
    if limit_exceeded {
        return Err(QueryError::LimitExceeded(format!(
            "scripthash UTXO count exceeds server limit of {MAX_SCRIPTHASH_UTXOS}"
        )));
    }
    if let Some(msg) = lookup_err {
        return Err(QueryError::Internal(msg));
    }
    scan_res.map_err(|err| QueryError::Internal(err.to_string()))?;
    Ok(map)
}

fn scan_mempool_for_scripthash(
    mempool: &Mutex<Mempool>,
    scripthash: &[u8; 32],
    confirmed_utxos: &HashMap<OutPoint, UtxoEntry>,
) -> Result<MempoolScripthashView, QueryError> {
    let guard = mempool
        .lock()
        .map_err(|_| QueryError::Internal("mempool lock poisoned".to_string()))?;

    let mut candidate_txids: HashSet<Hash256> = HashSet::new();
    if let Some(txids) = guard.txids_for_scripthash(scripthash) {
        if txids.len() > MAX_SCRIPTHASH_HISTORY_ITEMS {
            return Err(QueryError::LimitExceeded(format!(
                "scripthash mempool history exceeds server limit of {MAX_SCRIPTHASH_HISTORY_ITEMS} transactions"
            )));
        }
        candidate_txids.extend(txids.iter().copied());
    }

    let mut confirmed_spent = HashSet::new();
    for outpoint in confirmed_utxos.keys() {
        if let Some(spender) = guard.spender(outpoint) {
            confirmed_spent.insert(outpoint.clone());
            candidate_txids.insert(spender);
            if candidate_txids.len() > MAX_SCRIPTHASH_HISTORY_ITEMS {
                return Err(QueryError::LimitExceeded(format!(
                    "scripthash mempool history exceeds server limit of {MAX_SCRIPTHASH_HISTORY_ITEMS} transactions"
                )));
            }
        }
    }

    let mut unconfirmed_utxos = Vec::new();
    let mut unconfirmed_balance = 0i64;
    let mut mempool_stats = AddressStats::default();
    let mut touched_txs: HashMap<Hash256, (i64, i64, u64)> =
        HashMap::with_capacity(candidate_txids.len());

    for txid in candidate_txids {
        let Some(entry) = guard.get(&txid) else {
            continue;
        };
        let mut touches = false;
        let height = if entry.parents.is_empty() {
            0i64
        } else {
            -1i64
        };

        for (vout_idx, output) in entry.tx.vout.iter().enumerate() {
            if scripthash_from_script_pubkey(&output.script_pubkey) == *scripthash {
                touches = true;
                unconfirmed_balance = unconfirmed_balance.saturating_add(output.value);
                mempool_stats.funded_txo_count = mempool_stats.funded_txo_count.saturating_add(1);
                mempool_stats.funded_txo_sum =
                    mempool_stats.funded_txo_sum.saturating_add(output.value);

                let outpoint = OutPoint {
                    hash: entry.txid,
                    index: vout_idx as u32,
                };
                if !guard.is_spent(&outpoint) {
                    if unconfirmed_utxos.len() >= MAX_SCRIPTHASH_UTXOS {
                        return Err(QueryError::LimitExceeded(format!(
                            "scripthash unconfirmed UTXO count exceeds server limit of {MAX_SCRIPTHASH_UTXOS}"
                        )));
                    }
                    unconfirmed_utxos.push(ScripthashUtxo {
                        txid: entry.txid,
                        vout: vout_idx as u32,
                        height: 0,
                        value: output.value,
                        confirmed: false,
                    });
                }
            }
        }

        for input in &entry.tx.vin {
            if let Some(prev) = confirmed_utxos.get(&input.prevout) {
                touches = true;
                unconfirmed_balance = unconfirmed_balance.saturating_sub(prev.value);
                mempool_stats.spent_txo_count = mempool_stats.spent_txo_count.saturating_add(1);
                mempool_stats.spent_txo_sum =
                    mempool_stats.spent_txo_sum.saturating_add(prev.value);
            } else if let Some(prev) = guard.prevout(&input.prevout) {
                if scripthash_from_script_pubkey(&prev.script_pubkey) == *scripthash {
                    touches = true;
                    unconfirmed_balance = unconfirmed_balance.saturating_sub(prev.value);
                    mempool_stats.spent_txo_count = mempool_stats.spent_txo_count.saturating_add(1);
                    mempool_stats.spent_txo_sum =
                        mempool_stats.spent_txo_sum.saturating_add(prev.value);
                }
            }
        }

        if touches {
            touched_txs.insert(entry.txid, (height, entry.fee, entry.time));
        }
    }

    mempool_stats.tx_count = touched_txs.len() as u64;
    let mut mempool_txs: Vec<(Hash256, i64, i64, u64)> = touched_txs
        .into_iter()
        .map(|(txid, (height, fee, time))| (txid, height, fee, time))
        .collect();
    mempool_txs.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.3.cmp(&b.3))
            .then_with(|| a.0.cmp(&b.0))
    });

    Ok(MempoolScripthashView {
        confirmed_spent,
        unconfirmed_utxos,
        unconfirmed_balance,
        mempool_stats,
        mempool_txs,
    })
}

fn query_scripthash_balance<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    scripthash: &[u8; 32],
) -> Result<(i64, i64), QueryError> {
    let confirmed_utxos = collect_confirmed_utxos(ctx.chainstate.as_ref(), scripthash)?;
    let confirmed: i64 = confirmed_utxos
        .values()
        .fold(0i64, |acc, entry| acc.saturating_add(entry.value));
    let mempool_view =
        scan_mempool_for_scripthash(ctx.mempool.as_ref(), scripthash, &confirmed_utxos)?;
    Ok((confirmed, mempool_view.unconfirmed_balance))
}

fn query_scripthash_utxos<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    scripthash: &[u8; 32],
) -> Result<Vec<ScripthashUtxo>, QueryError> {
    let confirmed_utxos = collect_confirmed_utxos(ctx.chainstate.as_ref(), scripthash)?;
    let mempool_view =
        scan_mempool_for_scripthash(ctx.mempool.as_ref(), scripthash, &confirmed_utxos)?;

    let unspent_confirmed_count = confirmed_utxos
        .len()
        .saturating_sub(mempool_view.confirmed_spent.len());
    let total_utxos = unspent_confirmed_count.saturating_add(mempool_view.unconfirmed_utxos.len());
    if total_utxos > MAX_SCRIPTHASH_UTXOS {
        return Err(QueryError::LimitExceeded(format!(
            "scripthash UTXO count exceeds server limit of {MAX_SCRIPTHASH_UTXOS}"
        )));
    }

    let mut utxos = Vec::with_capacity(total_utxos);
    for (outpoint, entry) in &confirmed_utxos {
        if mempool_view.confirmed_spent.contains(outpoint) {
            continue;
        }
        utxos.push(ScripthashUtxo {
            txid: outpoint.hash,
            vout: outpoint.index,
            height: entry.height,
            value: entry.value,
            confirmed: true,
        });
    }
    utxos.extend(mempool_view.unconfirmed_utxos);
    utxos.sort_by(|a, b| {
        (!a.confirmed)
            .cmp(&(!b.confirmed))
            .then_with(|| a.height.cmp(&b.height))
            .then_with(|| a.txid.cmp(&b.txid))
            .then_with(|| a.vout.cmp(&b.vout))
    });
    Ok(utxos)
}

fn query_scripthash_history<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    scripthash: &[u8; 32],
) -> Result<Vec<HistoryItem>, QueryError> {
    require_address_index(ctx.chainstate.as_ref())?;
    let index_key = index_key_from_scripthash(scripthash);

    let mut confirmed_txs: BTreeSet<(u32, u32, Hash256)> = BTreeSet::new();
    let mut scanned_deltas = 0usize;
    let mut limit_exceeded = false;
    let mut visitor = |delta: fluxd_chainstate::address_deltas::AddressDeltaEntry| {
        scanned_deltas = scanned_deltas.saturating_add(1);
        if scanned_deltas > MAX_SCRIPTHASH_DELTA_SCAN {
            limit_exceeded = true;
            return Err(StoreError::Backend(String::new()));
        }
        confirmed_txs.insert((delta.height, delta.tx_index, delta.txid));
        if confirmed_txs.len() > MAX_SCRIPTHASH_HISTORY_ITEMS {
            limit_exceeded = true;
            return Err(StoreError::Backend(String::new()));
        }
        Ok(())
    };
    let scan_res = ctx
        .chainstate
        .for_each_address_delta_by_script_hash(&index_key, &mut visitor);
    if limit_exceeded {
        return Err(QueryError::LimitExceeded(format!(
            "scripthash history exceeds server limit of {MAX_SCRIPTHASH_HISTORY_ITEMS} transactions"
        )));
    }
    scan_res.map_err(|err| QueryError::Internal(err.to_string()))?;

    let confirmed_utxos = collect_confirmed_utxos(ctx.chainstate.as_ref(), scripthash)?;
    let mempool_view =
        scan_mempool_for_scripthash(ctx.mempool.as_ref(), scripthash, &confirmed_utxos)?;

    let total_items = confirmed_txs
        .len()
        .saturating_add(mempool_view.mempool_txs.len());
    if total_items > MAX_SCRIPTHASH_HISTORY_ITEMS {
        return Err(QueryError::LimitExceeded(format!(
            "scripthash history exceeds server limit of {MAX_SCRIPTHASH_HISTORY_ITEMS} transactions"
        )));
    }

    let mut history = Vec::with_capacity(total_items);
    for (height, _tx_index, txid) in confirmed_txs {
        history.push(HistoryItem {
            tx_hash: hash256_to_hex(&txid),
            height: i64::from(height),
            fee: None,
        });
    }
    for (txid, height, fee, _time) in mempool_view.mempool_txs {
        history.push(HistoryItem {
            tx_hash: hash256_to_hex(&txid),
            height,
            fee: Some(fee),
        });
    }
    Ok(history)
}

fn query_scripthash_stats<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    scripthash: &[u8; 32],
) -> Result<(AddressStats, AddressStats), QueryError> {
    require_address_index(ctx.chainstate.as_ref())?;
    let index_key = index_key_from_scripthash(scripthash);
    let mut chain_stats = AddressStats::default();
    let mut last_tx: Option<(u32, u32, Hash256)> = None;
    let mut scanned_deltas = 0usize;
    let mut limit_exceeded = false;

    let mut visitor = |delta: fluxd_chainstate::address_deltas::AddressDeltaEntry| {
        scanned_deltas = scanned_deltas.saturating_add(1);
        if scanned_deltas > MAX_SCRIPTHASH_DELTA_SCAN {
            limit_exceeded = true;
            return Err(StoreError::Backend(String::new()));
        }
        let tx_key = (delta.height, delta.tx_index, delta.txid);
        if last_tx != Some(tx_key) {
            chain_stats.tx_count = chain_stats.tx_count.saturating_add(1);
            if chain_stats.tx_count > MAX_SCRIPTHASH_HISTORY_ITEMS as u64 {
                limit_exceeded = true;
                return Err(StoreError::Backend(String::new()));
            }
            last_tx = Some(tx_key);
        }
        if delta.spending {
            chain_stats.spent_txo_count = chain_stats.spent_txo_count.saturating_add(1);
            chain_stats.spent_txo_sum = chain_stats
                .spent_txo_sum
                .saturating_add(delta.satoshis.saturating_abs());
        } else {
            chain_stats.funded_txo_count = chain_stats.funded_txo_count.saturating_add(1);
            chain_stats.funded_txo_sum = chain_stats.funded_txo_sum.saturating_add(delta.satoshis);
        }
        Ok(())
    };
    let scan_res = ctx
        .chainstate
        .for_each_address_delta_by_script_hash(&index_key, &mut visitor);
    if limit_exceeded {
        return Err(QueryError::LimitExceeded(format!(
            "scripthash history exceeds server limit of {MAX_SCRIPTHASH_HISTORY_ITEMS} transactions"
        )));
    }
    scan_res.map_err(|err| QueryError::Internal(err.to_string()))?;

    let confirmed_utxos = collect_confirmed_utxos(ctx.chainstate.as_ref(), scripthash)?;
    let mempool_view =
        scan_mempool_for_scripthash(ctx.mempool.as_ref(), scripthash, &confirmed_utxos)?;
    Ok((chain_stats, mempool_view.mempool_stats))
}

#[derive(Clone, Debug)]
struct ResolvedTx {
    tx: Transaction,
    raw: Vec<u8>,
    confirmed: bool,
    block_height: Option<i32>,
    block_hash: Option<Hash256>,
    block_time: Option<u32>,
    mempool_fee: Option<i64>,
}

fn lookup_transaction<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    txid: &Hash256,
) -> Result<ResolvedTx, QueryError> {
    {
        let guard = ctx
            .mempool
            .lock()
            .map_err(|_| QueryError::Internal("mempool lock poisoned".to_string()))?;
        if let Some(entry) = guard.get(txid) {
            return Ok(ResolvedTx {
                tx: entry.tx.clone(),
                raw: entry.raw.clone(),
                confirmed: false,
                block_height: None,
                block_hash: None,
                block_time: None,
                mempool_fee: Some(entry.fee),
            });
        }
    }

    let Some(location) = ctx
        .chainstate
        .tx_location(txid)
        .map_err(|err| QueryError::Internal(err.to_string()))?
    else {
        if !ctx.chainstate.index_ready(SecondaryIndex::Tx) {
            return Err(QueryError::IndexDisabled(
                "txindex unavailable. Enable --txindex and rebuild missing history with --reindex-txindex."
                    .to_string(),
            ));
        }
        return Err(QueryError::NotFound("transaction not found".to_string()));
    };

    let block_bytes = ctx
        .chainstate
        .read_block(location.block)
        .map_err(|err| QueryError::Internal(err.to_string()))?;
    let block = Block::consensus_decode(&block_bytes)
        .map_err(|err| QueryError::Internal(format!("block decode failed: {err}")))?;
    let tx = block
        .transactions
        .get(location.index as usize)
        .ok_or_else(|| QueryError::Internal("transaction index out of range".to_string()))?
        .clone();
    let raw = tx
        .consensus_encode()
        .map_err(|err| QueryError::Internal(err.to_string()))?;
    let block_hash = block.header.hash();
    let block_height = ctx
        .chainstate
        .header_entry(&block_hash)
        .map_err(|err| QueryError::Internal(err.to_string()))?
        .map(|entry| entry.height);

    Ok(ResolvedTx {
        tx,
        raw,
        confirmed: true,
        block_height,
        block_hash: Some(block_hash),
        block_time: Some(block.header.time),
        mempool_fee: None,
    })
}

fn broadcast_raw_tx_hex<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    hex_str: &str,
) -> Result<Hash256, QueryError> {
    let raw = decode_hex(hex_str)
        .ok_or_else(|| QueryError::InvalidParams("invalid raw transaction hex".to_string()))?;
    match rpc::submit_raw_transaction(
        ctx.chainstate.as_ref(),
        ctx.mempool.as_ref(),
        ctx.mempool_policy.as_ref(),
        ctx.mempool_metrics.as_ref(),
        ctx.fee_estimator.as_ref(),
        &ctx.mempool_flags,
        ctx.chain_params.as_ref(),
        &ctx.tx_announce,
        true,
        true,
        raw,
    ) {
        Ok(txid) => {
            ctx.mempool_metrics.note_rpc_accept();
            Ok(txid)
        }
        Err(err) => {
            ctx.mempool_metrics.note_rpc_reject();
            Err(QueryError::BroadcastRejected(err.message().to_string()))
        }
    }
}

fn build_header_checkpoint_proof<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    target_height: i32,
    cp_height: i32,
    best_height: i32,
    tip_hash: Hash256,
) -> Result<(Vec<String>, String), QueryError> {
    if cp_height < 0 || target_height < 0 || target_height > cp_height || cp_height > best_height {
        return Err(QueryError::InvalidParams(format!(
            "cp_height {cp_height} out of range for height {target_height} (tip {best_height})"
        )));
    }
    if cp_height > MAX_HEADER_CP_HEIGHT {
        return Err(QueryError::InvalidParams(format!(
            "cp_height {cp_height} exceeds server limit of {MAX_HEADER_CP_HEIGHT}"
        )));
    }
    let tree = match ctx.header_cp_cache.acquire_or_wait(cp_height, tip_hash)? {
        CpCacheLookup::Hit(cached) => cached,
        CpCacheLookup::Wait(flight) => flight.wait().map_err(QueryError::Internal)?,
        CpCacheLookup::Build(flight) => {
            let guard = CpBuildGuard {
                cache: ctx.header_cp_cache.as_ref(),
                key: (cp_height, tip_hash),
                flight,
                completed: false,
            };
            let build_res: Result<Arc<CachedHeaderMerkleTree>, QueryError> = (|| {
                let count = usize::try_from(cp_height + 1)
                    .map_err(|_| QueryError::InvalidParams("invalid cp_height".to_string()))?;
                let mut hashes = Vec::with_capacity(count);
                for h in 0..=cp_height {
                    let hash = ctx
                        .chainstate
                        .height_hash(h)
                        .map_err(|err| QueryError::Internal(err.to_string()))?
                        .ok_or_else(|| {
                            QueryError::NotFound(format!("header hash missing at height {h}"))
                        })?;
                    hashes.push(hash);
                }
                let built = Arc::new(CachedHeaderMerkleTree::build(&hashes));
                // Only cache if active tip did not change while reading height hashes.
                if ctx
                    .chainstate
                    .best_block()
                    .ok()
                    .flatten()
                    .is_some_and(|tip| tip.hash == tip_hash)
                {
                    ctx.header_cp_cache
                        .insert(cp_height, tip_hash, Arc::clone(&built));
                }
                Ok(built)
            })();
            match build_res {
                Ok(built) => {
                    guard.finish(Ok(Arc::clone(&built)));
                    built
                }
                Err(err) => {
                    guard.finish(Err(err.to_electrum_error().1));
                    return Err(err);
                }
            }
        }
    };
    let (branch, root) = tree
        .branch_and_root(target_height as usize)
        .ok_or_else(|| QueryError::Internal("failed to build header merkle proof".to_string()))?;
    let branch_hex = branch.iter().map(hash256_to_hex).collect();
    Ok((branch_hex, hash256_to_hex(&root)))
}

fn compute_median_time_past<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    start_hash: &Hash256,
) -> Result<u32, QueryError> {
    let mut times = Vec::with_capacity(11);
    let mut current = *start_hash;
    for _ in 0..11 {
        let Some(entry) = chainstate
            .header_entry(&current)
            .map_err(|err| QueryError::Internal(err.to_string()))?
        else {
            break;
        };
        times.push(entry.time);
        if entry.height <= 0 {
            break;
        }
        current = entry.prev_hash;
    }
    if times.is_empty() {
        return Ok(0);
    }
    times.sort_unstable();
    Ok(times[times.len() / 2])
}

// ============================================================================
// Electrum Protocol 1.4 TCP Server
// ============================================================================

/// Starts the Electrum 1.4 JSON-RPC TCP server on `addr`, stopping cleanly on `shutdown`.
pub async fn serve_electrum<S: KeyValueStore + Send + Sync + 'static>(
    addr: SocketAddr,
    ctx: Arc<ElectrumContext<S>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|err| format!("electrum bind failed on {addr}: {err}"))?;
    let bound_addr = listener.local_addr().unwrap_or(addr);
    log_info!("Electrum 1.4 TCP server listening on {bound_addr}");
    serve_electrum_with_listener(listener, ctx, ELECTRUM_IDLE_TIMEOUT, shutdown).await
}

/// Runs the Electrum server on a pre-bound [`TcpListener`] (useful for deterministic tests).
pub async fn serve_electrum_with_listener<S: KeyValueStore + Send + Sync + 'static>(
    listener: TcpListener,
    ctx: Arc<ElectrumContext<S>>,
    idle_timeout: Duration,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    serve_electrum_with_options(
        listener,
        ctx,
        idle_timeout,
        ELECTRUM_SUBSCRIPTION_DEBOUNCE,
        MAX_ELECTRUM_CONNS_PER_IP,
        shutdown,
    )
    .await
}

async fn serve_electrum_with_options<S: KeyValueStore + Send + Sync + 'static>(
    listener: TcpListener,
    ctx: Arc<ElectrumContext<S>>,
    idle_timeout: Duration,
    subscription_debounce: Duration,
    max_conns_per_ip: usize,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let conn_limit = Arc::new(Semaphore::new(MAX_ELECTRUM_CONNECTIONS));
    let ip_conn_tracker = Arc::new(PerIpConnTracker::new(max_conns_per_ip));
    let ip_cost_tracker = Arc::new(PerIpCostTracker::new(
        ELECTRUM_IP_COST_BUCKET_MAX,
        ELECTRUM_IP_COST_REFILL_PER_SEC,
    ));

    loop {
        let (stream, remote_addr) = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        log_warn!("electrum accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                }
            }
        };

        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let client_ip = canonical_ip(remote_addr.ip());
        let Some(ip_permit) = PerIpConnPermit::try_acquire(Arc::clone(&ip_conn_tracker), client_ip)
        else {
            log_debug!(
                "refusing electrum connection from {}: per-IP limit ({}) reached",
                client_ip,
                max_conns_per_ip
            );
            drop(permit);
            drop(stream);
            continue;
        };

        let ctx = Arc::clone(&ctx);
        let ip_cost_tracker = Arc::clone(&ip_cost_tracker);
        let conn_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ip_permit = ip_permit;
            if let Err(err) = handle_electrum_connection(
                stream,
                client_ip,
                ctx,
                idle_timeout,
                subscription_debounce,
                ip_cost_tracker,
                conn_shutdown,
            )
            .await
            {
                log_debug!("electrum connection closed: {err}");
            }
        });
    }

    Ok(())
}

#[derive(Default)]
struct ElectrumSessionState {
    headers_subscribed: bool,
    last_header_tip: Option<(i32, Hash256)>,
    last_seen_block: Option<(i32, Hash256)>,
    /// Map from raw Electrum scripthash to `(lowercase_hex, last_status, has_unconfirmed)`.
    scripthash_subs: HashMap<[u8; 32], (String, Option<String>, bool)>,
    /// Remainder of affected scripthashes deferred to subsequent debounce ticks so no
    /// subscription update is ever silently dropped on reorgs or full rescans.
    deferred_scripthashes: std::collections::VecDeque<[u8; 32]>,
}

#[derive(Default)]
struct PendingSubUpdates {
    check_headers: bool,
    txids: Vec<Hash256>,
    txid_set: HashSet<Hash256>,
    blocks: Vec<Hash256>,
    block_set: HashSet<Hash256>,
    full_rescan: bool,
    deadline: Option<tokio::time::Instant>,
}

impl PendingSubUpdates {
    fn arm(&mut self, debounce: Duration) {
        if self.deadline.is_none() {
            self.deadline = Some(tokio::time::Instant::now() + debounce);
        }
    }

    fn note_block(&mut self, block_hash: Option<Hash256>, want_headers: bool, want_sh: bool) {
        if want_headers {
            self.check_headers = true;
        }
        if want_sh && !self.full_rescan {
            match block_hash {
                Some(hash) => {
                    if self.block_set.len() >= MAX_PENDING_SUBSCRIPTION_BLOCKS {
                        self.full_rescan = true;
                        self.blocks.clear();
                        self.block_set.clear();
                    } else if self.block_set.insert(hash) {
                        self.blocks.push(hash);
                    }
                }
                None => {
                    self.full_rescan = true;
                    self.blocks.clear();
                    self.block_set.clear();
                }
            }
        }
    }

    fn note_tx(&mut self, txid: Option<Hash256>) {
        if self.full_rescan {
            return;
        }
        match txid {
            Some(id) => {
                if self.txid_set.len() >= MAX_PENDING_SUBSCRIPTION_TXS {
                    self.full_rescan = true;
                    self.txids.clear();
                    self.txid_set.clear();
                } else if self.txid_set.insert(id) {
                    self.txids.push(id);
                }
            }
            None => {
                self.full_rescan = true;
                self.txids.clear();
                self.txid_set.clear();
            }
        }
    }
}

fn resolve_tx_touched_scripthashes<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    txid: &Hash256,
) -> Option<Arc<HashSet<[u8; 32]>>> {
    if let Some(cached) = ctx.touched_cache.get_tx(txid) {
        return Some(cached);
    }
    let (mut touched, prevouts_to_lookup) = {
        let guard = ctx.mempool.lock().ok()?;
        let entry = guard.get(txid)?;
        let mut set: HashSet<[u8; 32]> = HashSet::new();
        if let Some(indexed) = guard.scripthashes_for_tx(txid) {
            set.extend(indexed.iter().copied());
        } else {
            for output in &entry.tx.vout {
                set.insert(scripthash_from_script_pubkey(&output.script_pubkey));
            }
        }
        let mut confirmed_prevouts = Vec::new();
        for input in &entry.tx.vin {
            if let Some(prev) = guard.prevout(&input.prevout) {
                set.insert(scripthash_from_script_pubkey(&prev.script_pubkey));
            } else {
                confirmed_prevouts.push(input.prevout.clone());
            }
        }
        (set, confirmed_prevouts)
    };
    for outpoint in prevouts_to_lookup {
        if let Ok(Some(entry)) = ctx.chainstate.utxo_entry(&outpoint) {
            touched.insert(scripthash_from_script_pubkey(&entry.script_pubkey));
        }
    }
    let arc = Arc::new(touched);
    ctx.touched_cache.insert_tx(*txid, Arc::clone(&arc));
    Some(arc)
}

fn resolve_block_touched_scripthashes<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    block_hash: &Hash256,
) -> Option<Arc<HashSet<[u8; 32]>>> {
    if let Some(cached) = ctx.touched_cache.get_block(block_hash) {
        return Some(cached);
    }
    let loc = ctx.chainstate.block_location(block_hash).ok()??;
    let bytes = ctx.chainstate.read_block(loc).ok()?;
    let block = Block::consensus_decode(&bytes).ok()?;
    let mut touched: HashSet<[u8; 32]> = HashSet::new();
    let mut has_non_coinbase_inputs = false;
    for (tx_idx, tx) in block.transactions.iter().enumerate() {
        for output in &tx.vout {
            touched.insert(scripthash_from_script_pubkey(&output.script_pubkey));
        }
        if tx_idx > 0 && !tx.vin.is_empty() {
            has_non_coinbase_inputs = true;
        }
    }
    if has_non_coinbase_inputs {
        let undo = ctx
            .chainstate
            .read_block_undo(block_hash, &block.header.prev_block)
            .ok()??;
        for spent in &undo.spent {
            touched.insert(scripthash_from_script_pubkey(&spent.entry.script_pubkey));
        }
    }
    let arc = Arc::new(touched);
    ctx.touched_cache
        .insert_block(*block_hash, Arc::clone(&arc));
    Some(arc)
}

fn select_affected_subscriptions<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    subs: &HashMap<[u8; 32], (String, Option<String>, bool)>,
    last_seen_block: Option<(i32, Hash256)>,
    blocks: &[Hash256],
    txids: &[Hash256],
    full_rescan: bool,
) -> (Vec<[u8; 32]>, Option<(i32, Hash256)>) {
    let mut next_seen_block = last_seen_block;
    if subs.is_empty() {
        return (Vec::new(), next_seen_block);
    }
    if full_rescan {
        if let Ok(Some(tip)) = ctx.chainstate.best_block() {
            next_seen_block = Some((tip.height, tip.hash));
        }
        return (subs.keys().copied().collect(), next_seen_block);
    }

    let mut affected: HashSet<[u8; 32]> = HashSet::new();
    let mut need_full = false;

    for &block_hash in blocks {
        match ctx.chainstate.header_entry(&block_hash) {
            Ok(Some(entry)) => {
                if let Some((_, prev_tip)) = next_seen_block {
                    if entry.prev_hash != prev_tip {
                        need_full = true;
                    }
                }
                next_seen_block = Some((entry.height, block_hash));
            }
            _ => {
                need_full = true;
            }
        }
        if need_full {
            break;
        }
        match resolve_block_touched_scripthashes(ctx, &block_hash) {
            Some(touched) => {
                for &sh in touched.iter() {
                    if subs.contains_key(&sh) {
                        affected.insert(sh);
                    }
                }
                // Any subscription with pending unconfirmed txs could also have been affected
                // by mempool conflicts or expirations purged when this block connected.
                for (&sh, (_, _, has_unconfirmed)) in subs {
                    if *has_unconfirmed {
                        affected.insert(sh);
                    }
                }
            }
            None => {
                need_full = true;
                break;
            }
        }
    }

    if !need_full {
        for &txid in txids {
            match resolve_tx_touched_scripthashes(ctx, &txid) {
                Some(touched) => {
                    for &sh in touched.iter() {
                        if subs.contains_key(&sh) {
                            affected.insert(sh);
                        }
                    }
                }
                None => {
                    // If a block also arrived in the same debounce window, that block's
                    // touched set (plus unconfirmed subs) covers mined mempool txs; otherwise
                    // fall back safely so evictions/RBFs are never missed.
                    if blocks.is_empty() {
                        need_full = true;
                        break;
                    }
                }
            }
        }
    }

    if need_full {
        if let Ok(Some(tip)) = ctx.chainstate.best_block() {
            next_seen_block = Some((tip.height, tip.hash));
        }
        return (subs.keys().copied().collect(), next_seen_block);
    }

    (affected.into_iter().collect(), next_seen_block)
}

enum ReadLineOutcome {
    Line(String),
    Eof,
    TooLarge,
}

async fn read_line_bounded(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<ReadLineOutcome, String> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            let trimmed_len = line_bytes
                .iter()
                .rev()
                .skip_while(|&&b| b == b'\n' || b == b'\r')
                .count();
            let raw_line = &line_bytes[..trimmed_len];
            if raw_line.len() > max_bytes {
                return Ok(ReadLineOutcome::TooLarge);
            }
            let text = String::from_utf8(raw_line.to_vec())
                .map_err(|_| "invalid utf-8 in electrum request".to_string())?;
            return Ok(ReadLineOutcome::Line(text));
        }

        if buf.len() > max_bytes {
            buf.clear();
            return Ok(ReadLineOutcome::TooLarge);
        }

        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|err| err.to_string())?;
        if read == 0 {
            if buf.is_empty() {
                return Ok(ReadLineOutcome::Eof);
            }
            let remaining = std::mem::take(buf);
            if remaining.len() > max_bytes {
                return Ok(ReadLineOutcome::TooLarge);
            }
            let text = String::from_utf8(remaining)
                .map_err(|_| "invalid utf-8 in electrum request".to_string())?;
            return Ok(ReadLineOutcome::Line(text));
        }
        buf.extend_from_slice(&chunk[..read]);
    }
}

async fn write_bytes_timed(stream: &mut TcpStream, bytes: &[u8]) -> Result<(), String> {
    tokio::time::timeout(ELECTRUM_WRITE_TIMEOUT, stream.write_all(bytes))
        .await
        .map_err(|_| "electrum write timed out".to_string())?
        .map_err(|err| err.to_string())
}

async fn write_json_line(stream: &mut TcpStream, payload: &Value) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(payload).map_err(|err| err.to_string())?;
    bytes.push(b'\n');
    write_bytes_timed(stream, &bytes).await
}

fn looks_like_http_request_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    ["GET ", "POST ", "PUT ", "HEAD ", "OPTIONS ", "DELETE "]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

async fn handle_electrum_connection<S: KeyValueStore + Send + Sync + 'static>(
    mut stream: TcpStream,
    client_ip: IpAddr,
    ctx: Arc<ElectrumContext<S>>,
    idle_timeout: Duration,
    subscription_debounce: Duration,
    ip_cost_tracker: Arc<PerIpCostTracker>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);
    let mut read_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut session = ElectrumSessionState::default();
    let mut conn_cost_bucket = CostBucket::new_at(
        ELECTRUM_CONN_COST_BUCKET_MAX,
        ELECTRUM_CONN_COST_REFILL_PER_SEC,
        Instant::now(),
    );
    let mut pending = PendingSubUpdates::default();
    let mut block_rx = ctx.block_announce.subscribe();
    let mut tx_rx = ctx.tx_announce.subscribe();
    let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut first_line = true;

    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                break;
            }
            _ = async {
                if let Some(deadline) = pending.deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if pending.deadline.is_some() => {
                let batch = std::mem::take(&mut pending);
                flush_subscription_updates(&mut stream, &ctx, &mut session, batch).await?;
                if !session.deferred_scripthashes.is_empty() {
                    pending.arm(subscription_debounce);
                }
            }
            block_event = block_rx.recv(), if session.headers_subscribed || !session.scripthash_subs.is_empty() => {
                match block_event {
                    Ok(block_hash) => {
                        pending.note_block(
                            Some(block_hash),
                            session.headers_subscribed,
                            !session.scripthash_subs.is_empty(),
                        );
                        pending.arm(subscription_debounce);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        pending.note_block(
                            None,
                            session.headers_subscribed,
                            !session.scripthash_subs.is_empty(),
                        );
                        pending.arm(subscription_debounce);
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            tx_event = tx_rx.recv(), if !session.scripthash_subs.is_empty() => {
                match tx_event {
                    Ok(txid) => {
                        pending.note_tx(Some(txid));
                        pending.arm(subscription_debounce);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        pending.note_tx(None);
                        pending.arm(subscription_debounce);
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            read_res = read_line_bounded(&mut stream, &mut read_buf, MAX_ELECTRUM_LINE_BYTES) => {
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                match read_res? {
                    ReadLineOutcome::Eof => break,
                    ReadLineOutcome::TooLarge => {
                        let err_resp = jsonrpc_error(
                            Value::Null,
                            JSONRPC_INVALID_REQUEST,
                            format!("request line exceeds {MAX_ELECTRUM_LINE_BYTES} byte limit"),
                        );
                        let _ = write_json_line(&mut stream, &err_resp).await;
                        break;
                    }
                    ReadLineOutcome::Line(line) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        if first_line {
                            first_line = false;
                            if looks_like_http_request_line(&line) {
                                // Cross-protocol protection: immediately close TCP connections
                                // whose first line looks like an HTTP request (e.g. browser fetch).
                                break;
                            }
                        }
                        process_and_write_electrum_line(
                            &mut stream,
                            &line,
                            &ctx,
                            &mut session,
                            &mut conn_cost_bucket,
                            ip_cost_tracker.as_ref(),
                            client_ip,
                        )
                        .await?;
                    }
                }
            }
        }
    }

    let _ = stream.shutdown().await;
    Ok(())
}

async fn flush_subscription_updates<S: KeyValueStore + Send + Sync + 'static>(
    stream: &mut TcpStream,
    ctx: &Arc<ElectrumContext<S>>,
    session: &mut ElectrumSessionState,
    batch: PendingSubUpdates,
) -> Result<(), String> {
    if batch.check_headers && session.headers_subscribed {
        let ctx_clone = Arc::clone(ctx);
        let tip_res =
            tokio::task::spawn_blocking(move || best_tip_header(ctx_clone.chainstate.as_ref()))
                .await
                .map_err(|err| err.to_string())?;
        if let Ok((height, hash, header_bytes)) = tip_res {
            if session.last_header_tip != Some((height, hash)) {
                session.last_header_tip = Some((height, hash));
                let notif = json!({
                    "jsonrpc": "2.0",
                    "method": "blockchain.headers.subscribe",
                    "params": [{
                        "height": height,
                        "hex": encode_hex(&header_bytes),
                    }]
                });
                write_json_line(stream, &notif).await?;
            }
        }
    }

    if !session.scripthash_subs.is_empty()
        && (!session.deferred_scripthashes.is_empty()
            || batch.full_rescan
            || !batch.blocks.is_empty()
            || !batch.txids.is_empty())
    {
        let subs_snapshot = session.scripthash_subs.clone();
        let mut deferred_in = std::mem::take(&mut session.deferred_scripthashes);
        let last_seen_block = session.last_seen_block;
        let blocks = batch.blocks;
        let txids = batch.txids;
        let full_rescan = batch.full_rescan;
        let has_new_events = full_rescan || !blocks.is_empty() || !txids.is_empty();
        let ctx_clone = Arc::clone(ctx);
        let (updates, next_seen_block, deferred_out) = tokio::task::spawn_blocking(move || {
            let (new_candidates, next_seen) = if has_new_events {
                select_affected_subscriptions(
                    ctx_clone.as_ref(),
                    &subs_snapshot,
                    last_seen_block,
                    &blocks,
                    &txids,
                    full_rescan,
                )
            } else {
                (Vec::new(), last_seen_block)
            };
            let mut queued_set: HashSet<[u8; 32]> = deferred_in.iter().copied().collect();
            for sh in new_candidates {
                if queued_set.insert(sh) {
                    deferred_in.push_back(sh);
                }
            }
            let mut changed = Vec::new();
            let mut processed = 0usize;
            while processed < MAX_SUBSCRIPTION_RECOMPUTES_PER_TICK {
                let Some(sh) = deferred_in.pop_front() else {
                    break;
                };
                let Some((hex, prev_status, prev_unconfirmed)) = subs_snapshot.get(&sh) else {
                    continue;
                };
                processed += 1;
                if let Ok(history) = query_scripthash_history(ctx_clone.as_ref(), &sh) {
                    let next_status = compute_scripthash_status(&history);
                    let next_unconfirmed = history.iter().any(|item| item.height <= 0);
                    if next_status != *prev_status || next_unconfirmed != *prev_unconfirmed {
                        let status_changed = next_status != *prev_status;
                        changed.push((
                            sh,
                            hex.clone(),
                            next_status,
                            next_unconfirmed,
                            status_changed,
                        ));
                    }
                }
            }
            (changed, next_seen, deferred_in)
        })
        .await
        .map_err(|err| err.to_string())?;

        session.last_seen_block = next_seen_block;
        session.deferred_scripthashes = deferred_out;
        for (sh, hex, next_status, next_unconfirmed, status_changed) in updates {
            if let Some(entry) = session.scripthash_subs.get_mut(&sh) {
                entry.1 = next_status.clone();
                entry.2 = next_unconfirmed;
            }
            if status_changed {
                let notif = json!({
                    "jsonrpc": "2.0",
                    "method": "blockchain.scripthash.subscribe",
                    "params": [hex, next_status],
                });
                write_json_line(stream, &notif).await?;
            }
        }
    }

    Ok(())
}

async fn process_and_write_electrum_line<S: KeyValueStore + Send + Sync + 'static>(
    stream: &mut TcpStream,
    line: &str,
    ctx: &Arc<ElectrumContext<S>>,
    session: &mut ElectrumSessionState,
    conn_cost_bucket: &mut CostBucket,
    ip_cost_tracker: &PerIpCostTracker,
    client_ip: IpAddr,
) -> Result<(), String> {
    let parsed: Value = match serde_json::from_str(line) {
        Ok(val) => val,
        Err(_) => {
            if !consume_request_cost(conn_cost_bucket, ip_cost_tracker, client_ip, 1.0) {
                let err = jsonrpc_error(
                    Value::Null,
                    ELECTRUM_SERVER_ERROR,
                    "rate limit exceeded; slow down requests",
                );
                return write_json_line(stream, &err).await;
            }
            let err = jsonrpc_error(Value::Null, JSONRPC_PARSE_ERROR, "invalid JSON");
            return write_json_line(stream, &err).await;
        }
    };

    match parsed {
        Value::Array(items) => {
            if items.is_empty() {
                let err =
                    jsonrpc_error(Value::Null, JSONRPC_INVALID_REQUEST, "empty batch request");
                return write_json_line(stream, &err).await;
            }
            if items.len() > MAX_ELECTRUM_BATCH_SIZE {
                let err = jsonrpc_error(
                    Value::Null,
                    JSONRPC_INVALID_REQUEST,
                    format!("batch size exceeds limit of {MAX_ELECTRUM_BATCH_SIZE}"),
                );
                return write_json_line(stream, &err).await;
            }
            // Stream batch responses incrementally with a hard total batch byte cap so large
            // batches cannot buffer multi-megabyte JSON arrays in memory.
            let mut written_any = false;
            let mut total_batch_bytes: usize = 2; // '[' and "]\n"
            let mut batch_cap_hit = false;

            for item in items {
                let item_id = item.as_object().and_then(|obj| obj.get("id").cloned());
                let resp_opt = if batch_cap_hit {
                    item_id.map(|id| {
                        jsonrpc_error(
                            id,
                            ELECTRUM_SERVER_ERROR,
                            "batch response exceeds server byte limit",
                        )
                    })
                } else {
                    dispatch_electrum_object(
                        item,
                        ctx,
                        session,
                        conn_cost_bucket,
                        ip_cost_tracker,
                        client_ip,
                    )
                    .await
                };

                let Some(resp) = resp_opt else {
                    continue;
                };
                let mut item_bytes = serde_json::to_vec(&resp).map_err(|err| err.to_string())?;
                if !batch_cap_hit {
                    charge_response_byte_cost(
                        conn_cost_bucket,
                        ip_cost_tracker,
                        client_ip,
                        item_bytes.len(),
                    );
                }
                let sep_len = usize::from(written_any);
                if !batch_cap_hit
                    && total_batch_bytes
                        .saturating_add(sep_len)
                        .saturating_add(item_bytes.len())
                        > MAX_ELECTRUM_BATCH_RESPONSE_BYTES
                {
                    batch_cap_hit = true;
                    let cap_err = jsonrpc_error(
                        resp.get("id").cloned().unwrap_or(Value::Null),
                        ELECTRUM_SERVER_ERROR,
                        "batch response exceeds server byte limit",
                    );
                    item_bytes = serde_json::to_vec(&cap_err).map_err(|err| err.to_string())?;
                }
                if !written_any {
                    write_bytes_timed(stream, b"[").await?;
                    written_any = true;
                } else {
                    write_bytes_timed(stream, b",").await?;
                }
                write_bytes_timed(stream, &item_bytes).await?;
                total_batch_bytes = total_batch_bytes
                    .saturating_add(sep_len)
                    .saturating_add(item_bytes.len());
            }
            if written_any {
                write_bytes_timed(stream, b"]\n").await?;
            }
            Ok(())
        }
        Value::Object(_) => {
            if let Some(resp) = dispatch_electrum_object(
                parsed,
                ctx,
                session,
                conn_cost_bucket,
                ip_cost_tracker,
                client_ip,
            )
            .await
            {
                let mut bytes = serde_json::to_vec(&resp).map_err(|err| err.to_string())?;
                charge_response_byte_cost(
                    conn_cost_bucket,
                    ip_cost_tracker,
                    client_ip,
                    bytes.len(),
                );
                bytes.push(b'\n');
                write_bytes_timed(stream, &bytes).await?;
            }
            Ok(())
        }
        _ => {
            let err = jsonrpc_error(
                Value::Null,
                JSONRPC_INVALID_REQUEST,
                "request must be a JSON object or batch array",
            );
            write_json_line(stream, &err).await
        }
    }
}

async fn dispatch_electrum_object<S: KeyValueStore + Send + Sync + 'static>(
    raw: Value,
    ctx: &Arc<ElectrumContext<S>>,
    session: &mut ElectrumSessionState,
    conn_cost_bucket: &mut CostBucket,
    ip_cost_tracker: &PerIpCostTracker,
    client_ip: IpAddr,
) -> Option<Value> {
    let Some(obj) = raw.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "batch entry must be a JSON object",
        ));
    };

    let has_id = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(jsonrpc_error(
            id,
            JSONRPC_INVALID_REQUEST,
            "missing or non-string method",
        ));
    };
    let method = method.to_string();

    let params = match obj.get("params") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => {
            return Some(jsonrpc_error(
                id,
                JSONRPC_INVALID_PARAMS,
                "params must be an array",
            ));
        }
    };

    let cost = electrum_method_cost(&method, &params);
    if !consume_request_cost(conn_cost_bucket, ip_cost_tracker, client_ip, cost) {
        return if has_id {
            Some(jsonrpc_error(
                id,
                ELECTRUM_SERVER_ERROR,
                "rate limit exceeded; slow down requests",
            ))
        } else {
            None
        };
    }

    let ctx_clone = Arc::clone(ctx);
    let method_for_task = method.clone();
    let result = tokio::task::spawn_blocking(move || {
        execute_electrum_method(ctx_clone.as_ref(), &method_for_task, &params)
    })
    .await;

    let outcome = match result {
        Ok(res) => res,
        Err(err) => Err((JSONRPC_INTERNAL_ERROR, format!("worker task failed: {err}"))),
    };

    let response = match outcome {
        Ok((value, sub_effect)) => {
            let final_value = apply_session_effect(session, sub_effect).unwrap_or(value);
            jsonrpc_ok(id, final_value)
        }
        Err((code, message)) => jsonrpc_error(id, code, message),
    };

    if has_id {
        Some(response)
    } else {
        None
    }
}

#[derive(Debug)]
enum SessionEffect {
    None,
    SubscribeHeaders(i32, Hash256),
    SubscribeScripthash(
        [u8; 32],
        String,
        Option<String>,
        bool,
        Option<(i32, Hash256)>,
    ),
    UnsubscribeScripthash([u8; 32]),
}

fn apply_session_effect(
    session: &mut ElectrumSessionState,
    effect: SessionEffect,
) -> Option<Value> {
    match effect {
        SessionEffect::None => None,
        SessionEffect::SubscribeHeaders(height, hash) => {
            session.headers_subscribed = true;
            session.last_header_tip = Some((height, hash));
            session.last_seen_block = Some((height, hash));
            None
        }
        SessionEffect::SubscribeScripthash(sh, hex, status, has_unconfirmed, tip) => {
            if session.last_seen_block.is_none() {
                session.last_seen_block = tip;
            }
            if session.scripthash_subs.contains_key(&sh)
                || session.scripthash_subs.len() < MAX_SCRIPTHASH_SUBSCRIPTIONS_PER_CONN
            {
                session
                    .scripthash_subs
                    .insert(sh, (hex, status, has_unconfirmed));
            }
            None
        }
        SessionEffect::UnsubscribeScripthash(sh) => {
            Some(Value::Bool(session.scripthash_subs.remove(&sh).is_some()))
        }
    }
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn parse_electrum_version_tuple(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn negotiate_electrum_version(params: &[Value]) -> Result<Value, (i64, String)> {
    if params.len() > 2 {
        return Err((
            JSONRPC_INVALID_PARAMS,
            "server.version expects 0 to 2 parameters".to_string(),
        ));
    }
    let supported = (1u32, 4u32, 0u32);
    if let Some(proto_val) = params.get(1) {
        let compatible = match proto_val {
            Value::String(ver) => parse_electrum_version_tuple(ver)
                .map(|(maj, min, _)| maj == supported.0 && min == supported.1)
                .unwrap_or(false),
            Value::Array(range) if range.len() == 2 => {
                let min_v = range[0].as_str().and_then(parse_electrum_version_tuple);
                let max_v = range[1].as_str().and_then(parse_electrum_version_tuple);
                match (min_v, max_v) {
                    (Some(lo), Some(hi)) => lo <= (1, 4, 2) && hi >= supported && lo <= hi,
                    _ => false,
                }
            }
            _ => {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "protocol_version must be a string or [min, max] array".to_string(),
                ));
            }
        };
        if !compatible {
            return Err((
                ELECTRUM_SERVER_ERROR,
                format!(
                    "unsupported protocol version; only {ELECTRUM_PROTOCOL_VERSION} is supported"
                ),
            ));
        }
    }
    Ok(json!([ELECTRUM_SERVER_VERSION, ELECTRUM_PROTOCOL_VERSION]))
}

fn parse_non_negative_i32(value: &Value, name: &str) -> Result<i32, (i64, String)> {
    let raw = value
        .as_i64()
        .ok_or_else(|| (JSONRPC_INVALID_PARAMS, format!("{name} must be an integer")))?;
    if raw < 0 {
        return Err((
            JSONRPC_INVALID_PARAMS,
            format!("{name} must be non-negative"),
        ));
    }
    i32::try_from(raw).map_err(|_| (JSONRPC_INVALID_PARAMS, format!("{name} out of range")))
}

fn parse_scripthash_param(
    params: &[Value],
    method: &str,
) -> Result<([u8; 32], String), (i64, String)> {
    if params.len() != 1 {
        return Err((
            JSONRPC_INVALID_PARAMS,
            format!("{method} expects 1 parameter (scripthash)"),
        ));
    }
    let hex_str = params[0].as_str().ok_or_else(|| {
        (
            JSONRPC_INVALID_PARAMS,
            "scripthash must be a hex string".to_string(),
        )
    })?;
    let sh = parse_electrum_scripthash(hex_str).map_err(|err| (JSONRPC_INVALID_PARAMS, err))?;
    Ok((sh, hex_str.to_ascii_lowercase()))
}

fn execute_electrum_method<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    method: &str,
    params: &[Value],
) -> Result<(Value, SessionEffect), (i64, String)> {
    match method {
        "server.version" => Ok((negotiate_electrum_version(params)?, SessionEffect::None)),
        "server.banner" => {
            if !params.is_empty() {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "server.banner takes no parameters".to_string(),
                ));
            }
            let banner = format!(
                "Welcome to {ELECTRUM_SERVER_VERSION} Electrum server (network: {:?})",
                ctx.chain_params.network
            );
            Ok((Value::String(banner), SessionEffect::None))
        }
        "server.ping" => {
            if !params.is_empty() {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "server.ping takes no parameters".to_string(),
                ));
            }
            Ok((Value::Null, SessionEffect::None))
        }
        "server.donation_address" => {
            if !params.is_empty() {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "server.donation_address takes no parameters".to_string(),
                ));
            }
            Ok((Value::String(String::new()), SessionEffect::None))
        }
        "server.features" => {
            if !params.is_empty() {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "server.features takes no parameters".to_string(),
                ));
            }
            let genesis_hash = hash256_to_hex(&ctx.chain_params.consensus.hash_genesis_block);
            Ok((
                json!({
                    "genesis_hash": genesis_hash,
                    "hosts": {},
                    "protocol_max": ELECTRUM_PROTOCOL_VERSION,
                    "protocol_min": ELECTRUM_PROTOCOL_VERSION,
                    "pruning": Value::Null,
                    "server_version": ELECTRUM_SERVER_VERSION,
                    "hash_function": "sha256",
                }),
                SessionEffect::None,
            ))
        }
        "blockchain.headers.subscribe" => {
            if !params.is_empty() {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.headers.subscribe takes no parameters".to_string(),
                ));
            }
            let (height, hash, header_bytes) =
                best_tip_header(ctx.chainstate.as_ref()).map_err(|err| err.to_electrum_error())?;
            Ok((
                json!({
                    "height": height,
                    "hex": encode_hex(&header_bytes),
                }),
                SessionEffect::SubscribeHeaders(height, hash),
            ))
        }
        "blockchain.block.header" => {
            if params.is_empty() || params.len() > 2 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.block.header expects 1 or 2 parameters (height, [cp_height])"
                        .to_string(),
                ));
            }
            let height = parse_non_negative_i32(&params[0], "height")?;
            let cp_height = if let Some(val) = params.get(1) {
                parse_non_negative_i32(val, "cp_height")?
            } else {
                0
            };
            let best_tip = ctx
                .chainstate
                .best_block()
                .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?
                .ok_or_else(|| (ELECTRUM_SERVER_ERROR, "no best block".to_string()))?;
            let best_height = best_tip.height;
            if height > best_height {
                return Err((
                    ELECTRUM_SERVER_ERROR,
                    format!("height {height} out of range (tip {best_height})"),
                ));
            }
            let block_hash = ctx
                .chainstate
                .height_hash(height)
                .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?
                .ok_or_else(|| {
                    (
                        ELECTRUM_SERVER_ERROR,
                        format!("block not found at height {height}"),
                    )
                })?;
            let header_bytes = load_header_bytes(ctx.chainstate.as_ref(), &block_hash)
                .map_err(|err| err.to_electrum_error())?
                .ok_or_else(|| {
                    (
                        ELECTRUM_SERVER_ERROR,
                        "block header unavailable".to_string(),
                    )
                })?;
            let header_hex = encode_hex(&header_bytes);
            if cp_height == 0 {
                return Ok((Value::String(header_hex), SessionEffect::None));
            }
            let (branch, root) =
                build_header_checkpoint_proof(ctx, height, cp_height, best_height, best_tip.hash)
                    .map_err(|err| err.to_electrum_error())?;
            Ok((
                json!({
                    "header": header_hex,
                    "branch": branch,
                    "root": root,
                }),
                SessionEffect::None,
            ))
        }
        "blockchain.block.headers" => {
            if params.len() < 2 || params.len() > 3 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.block.headers expects 2 or 3 parameters (start_height, count, [cp_height])"
                        .to_string(),
                ));
            }
            let start_height = parse_non_negative_i32(&params[0], "start_height")?;
            let requested_count = parse_non_negative_i32(&params[1], "count")? as usize;
            let cp_height = if let Some(val) = params.get(2) {
                parse_non_negative_i32(val, "cp_height")?
            } else {
                0
            };
            let capped_count = requested_count.min(MAX_BLOCK_HEADERS_COUNT);
            let best_tip = ctx
                .chainstate
                .best_block()
                .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?;
            let best_height = best_tip.as_ref().map(|tip| tip.height).unwrap_or(-1);

            let mut concat_bytes = Vec::new();
            let mut actual_count = 0usize;
            for offset in 0..capped_count {
                let Some(height) = start_height.checked_add(offset as i32) else {
                    break;
                };
                if height > best_height {
                    break;
                }
                let Some(hash) = ctx
                    .chainstate
                    .height_hash(height)
                    .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?
                else {
                    break;
                };
                let Some(header_bytes) = load_header_bytes(ctx.chainstate.as_ref(), &hash)
                    .map_err(|err| err.to_electrum_error())?
                else {
                    break;
                };
                if actual_count > 0
                    && concat_bytes.len().saturating_add(header_bytes.len())
                        > MAX_BLOCK_HEADERS_RAW_BYTES
                {
                    break;
                }
                concat_bytes.extend_from_slice(&header_bytes);
                actual_count += 1;
            }

            let mut obj = serde_json::Map::new();
            obj.insert("count".to_string(), json!(actual_count));
            obj.insert("hex".to_string(), Value::String(encode_hex(&concat_bytes)));
            obj.insert("max".to_string(), json!(MAX_BLOCK_HEADERS_COUNT));

            if cp_height > 0 && actual_count > 0 {
                let tip_hash = best_tip
                    .as_ref()
                    .map(|tip| tip.hash)
                    .ok_or_else(|| (ELECTRUM_SERVER_ERROR, "no best block".to_string()))?;
                let last_height = start_height + (actual_count as i32) - 1;
                let (branch, root) = build_header_checkpoint_proof(
                    ctx,
                    last_height,
                    cp_height,
                    best_height,
                    tip_hash,
                )
                .map_err(|err| err.to_electrum_error())?;
                obj.insert("branch".to_string(), json!(branch));
                obj.insert("root".to_string(), Value::String(root));
            } else if cp_height > 0 && actual_count == 0 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    format!("cp_height {cp_height} out of range (no headers returned)"),
                ));
            }

            Ok((Value::Object(obj), SessionEffect::None))
        }
        "blockchain.scripthash.get_balance" => {
            let (sh, _) = parse_scripthash_param(params, method)?;
            let (confirmed, unconfirmed) =
                query_scripthash_balance(ctx, &sh).map_err(|err| err.to_electrum_error())?;
            Ok((
                json!({
                    "confirmed": confirmed,
                    "unconfirmed": unconfirmed,
                }),
                SessionEffect::None,
            ))
        }
        "blockchain.scripthash.listunspent" => {
            let (sh, _) = parse_scripthash_param(params, method)?;
            let utxos = query_scripthash_utxos(ctx, &sh).map_err(|err| err.to_electrum_error())?;
            let list: Vec<Value> = utxos
                .into_iter()
                .map(|utxo| {
                    json!({
                        "tx_hash": hash256_to_hex(&utxo.txid),
                        "tx_pos": utxo.vout,
                        "height": if utxo.confirmed { utxo.height } else { 0 },
                        "value": utxo.value,
                    })
                })
                .collect();
            Ok((Value::Array(list), SessionEffect::None))
        }
        "blockchain.scripthash.get_history" => {
            let (sh, _) = parse_scripthash_param(params, method)?;
            let history =
                query_scripthash_history(ctx, &sh).map_err(|err| err.to_electrum_error())?;
            let list: Vec<Value> = history
                .into_iter()
                .map(|item| {
                    let mut map = serde_json::Map::new();
                    map.insert("tx_hash".to_string(), Value::String(item.tx_hash));
                    map.insert("height".to_string(), json!(item.height));
                    if let Some(fee) = item.fee {
                        map.insert("fee".to_string(), json!(fee));
                    }
                    Value::Object(map)
                })
                .collect();
            Ok((Value::Array(list), SessionEffect::None))
        }
        "blockchain.scripthash.subscribe" => {
            let (sh, hex) = parse_scripthash_param(params, method)?;
            let history =
                query_scripthash_history(ctx, &sh).map_err(|err| err.to_electrum_error())?;
            let has_unconfirmed = history.iter().any(|item| item.height <= 0);
            let status = compute_scripthash_status(&history);
            let tip = ctx
                .chainstate
                .best_block()
                .ok()
                .flatten()
                .map(|t| (t.height, t.hash));
            let value = match &status {
                Some(digest) => Value::String(digest.clone()),
                None => Value::Null,
            };
            Ok((
                value,
                SessionEffect::SubscribeScripthash(sh, hex, status, has_unconfirmed, tip),
            ))
        }
        "blockchain.scripthash.unsubscribe" => {
            let (sh, _) = parse_scripthash_param(params, method)?;
            Ok((Value::Bool(true), SessionEffect::UnsubscribeScripthash(sh)))
        }
        "blockchain.transaction.get" => {
            if params.is_empty() || params.len() > 2 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.transaction.get expects 1 or 2 parameters (tx_hash, [verbose])"
                        .to_string(),
                ));
            }
            let tx_hex = params[0].as_str().ok_or_else(|| {
                (
                    JSONRPC_INVALID_PARAMS,
                    "tx_hash must be a string".to_string(),
                )
            })?;
            let txid = parse_strict_hash256(tx_hex).map_err(|err| (JSONRPC_INVALID_PARAMS, err))?;
            let verbose = match params.get(1) {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => {
                    return Err((
                        JSONRPC_INVALID_PARAMS,
                        "verbose must be a boolean".to_string(),
                    ));
                }
            };

            let resolved = lookup_transaction(ctx, &txid).map_err(|err| err.to_electrum_error())?;
            let raw_hex = encode_hex(&resolved.raw);
            if !verbose {
                return Ok((Value::String(raw_hex), SessionEffect::None));
            }

            let mut obj = match rpc::tx_to_json(&resolved.tx, ctx.chain_params.network) {
                Ok(Value::Object(map)) => map,
                Ok(_) => {
                    return Err((
                        JSONRPC_INTERNAL_ERROR,
                        "unexpected transaction json format".to_string(),
                    ))
                }
                Err(err) => return Err((JSONRPC_INTERNAL_ERROR, err.message().to_string())),
            };
            obj.insert("hex".to_string(), Value::String(raw_hex));
            if let (Some(block_hash), Some(block_height), Some(block_time)) = (
                resolved.block_hash,
                resolved.block_height,
                resolved.block_time,
            ) {
                let best_height = ctx
                    .chainstate
                    .best_block()
                    .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?
                    .map(|tip| tip.height)
                    .unwrap_or(block_height);
                let confirmations = best_height
                    .saturating_sub(block_height)
                    .saturating_add(1)
                    .max(0);
                obj.insert(
                    "blockhash".to_string(),
                    Value::String(hash256_to_hex(&block_hash)),
                );
                obj.insert("confirmations".to_string(), json!(confirmations));
                obj.insert("time".to_string(), json!(block_time));
                obj.insert("blocktime".to_string(), json!(block_time));
                obj.insert("height".to_string(), json!(block_height));
            }
            Ok((Value::Object(obj), SessionEffect::None))
        }
        "blockchain.transaction.get_merkle" => {
            if params.len() != 2 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.transaction.get_merkle expects 2 parameters (tx_hash, height)"
                        .to_string(),
                ));
            }
            let tx_hex = params[0].as_str().ok_or_else(|| {
                (
                    JSONRPC_INVALID_PARAMS,
                    "tx_hash must be a string".to_string(),
                )
            })?;
            let txid = parse_strict_hash256(tx_hex).map_err(|err| (JSONRPC_INVALID_PARAMS, err))?;
            let height = parse_non_negative_i32(&params[1], "height")?;

            let block_hash = ctx
                .chainstate
                .height_hash(height)
                .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?
                .ok_or_else(|| {
                    (
                        ELECTRUM_SERVER_ERROR,
                        format!("block not found at height {height}"),
                    )
                })?;
            let location = ctx
                .chainstate
                .block_location(&block_hash)
                .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?
                .ok_or_else(|| (ELECTRUM_SERVER_ERROR, "block data unavailable".to_string()))?;
            let block_bytes = ctx
                .chainstate
                .read_block(location)
                .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?;
            let block = Block::consensus_decode(&block_bytes).map_err(|err| {
                (
                    JSONRPC_INTERNAL_ERROR,
                    format!("block decode failed: {err}"),
                )
            })?;

            let mut txids = Vec::with_capacity(block.transactions.len());
            let mut found_pos = None;
            for (idx, tx) in block.transactions.iter().enumerate() {
                let id = tx
                    .txid()
                    .map_err(|err| (JSONRPC_INTERNAL_ERROR, err.to_string()))?;
                if id == txid {
                    found_pos = Some(idx);
                }
                txids.push(id);
            }
            let pos = found_pos.ok_or_else(|| {
                (
                    ELECTRUM_SERVER_ERROR,
                    format!("transaction not found in block at height {height}"),
                )
            })?;
            let (branch, _root) = compute_merkle_branch(&txids, pos).ok_or_else(|| {
                (
                    JSONRPC_INTERNAL_ERROR,
                    "failed to compute merkle proof".to_string(),
                )
            })?;
            let merkle: Vec<String> = branch.iter().map(hash256_to_hex).collect();

            Ok((
                json!({
                    "block_height": height,
                    "merkle": merkle,
                    "pos": pos,
                }),
                SessionEffect::None,
            ))
        }
        "blockchain.transaction.broadcast" => {
            if params.len() != 1 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.transaction.broadcast expects 1 parameter (raw_tx)".to_string(),
                ));
            }
            let raw_hex = params[0].as_str().ok_or_else(|| {
                (
                    JSONRPC_INVALID_PARAMS,
                    "raw_tx must be a hex string".to_string(),
                )
            })?;
            let txid = broadcast_raw_tx_hex(ctx, raw_hex).map_err(|err| err.to_electrum_error())?;
            Ok((Value::String(hash256_to_hex(&txid)), SessionEffect::None))
        }
        "blockchain.estimatefee" => {
            if params.len() != 1 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.estimatefee expects 1 parameter (blocks)".to_string(),
                ));
            }
            let blocks_raw = params[0].as_i64().ok_or_else(|| {
                (
                    JSONRPC_INVALID_PARAMS,
                    "blocks must be an integer".to_string(),
                )
            })?;
            if blocks_raw <= 0 {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blocks must be a positive integer".to_string(),
                ));
            }
            let blocks = u32::try_from(blocks_raw).unwrap_or(u32::MAX);
            let estimate = ctx
                .fee_estimator
                .lock()
                .map_err(|_| {
                    (
                        JSONRPC_INTERNAL_ERROR,
                        "fee estimator lock poisoned".to_string(),
                    )
                })?
                .estimate_fee_per_kb(blocks);
            match estimate {
                Some(zat_per_kb) => Ok((
                    json!((zat_per_kb as f64) / (COIN as f64)),
                    SessionEffect::None,
                )),
                None => Ok((json!(-1), SessionEffect::None)),
            }
        }
        "blockchain.relayfee" => {
            if !params.is_empty() {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "blockchain.relayfee takes no parameters".to_string(),
                ));
            }
            let relay_fee = (ctx.mempool_policy.min_relay_fee_per_kb as f64) / (COIN as f64);
            Ok((json!(relay_fee), SessionEffect::None))
        }
        "mempool.get_fee_histogram" => {
            if !params.is_empty() {
                return Err((
                    JSONRPC_INVALID_PARAMS,
                    "mempool.get_fee_histogram takes no parameters".to_string(),
                ));
            }
            let guard = ctx
                .mempool
                .lock()
                .map_err(|_| (JSONRPC_INTERNAL_ERROR, "mempool lock poisoned".to_string()))?;
            let histogram = compute_fee_histogram(&guard);
            let pairs: Vec<Value> = histogram
                .into_iter()
                .map(|(rate, vsize)| json!([rate, vsize]))
                .collect();
            Ok((Value::Array(pairs), SessionEffect::None))
        }
        _ => Err((
            JSONRPC_METHOD_NOT_FOUND,
            format!("unknown method '{method}'"),
        )),
    }
}

// ============================================================================
// Esplora-Compatible REST API
// ============================================================================

fn esplora_script_type_name(script: &[u8]) -> &'static str {
    if script.first().copied() == Some(0x6a) {
        return "op_return";
    }
    match classify_script_pubkey(script) {
        ScriptType::P2Pkh => "p2pkh",
        ScriptType::P2Sh => "p2sh",
        ScriptType::P2Pk => "p2pk",
        ScriptType::P2Wpkh => "v0_p2wpkh",
        ScriptType::P2Wsh => "v0_p2wsh",
        ScriptType::Unknown => "unknown",
    }
}

fn esplora_vout_json(script_pubkey: &[u8], value: i64, network: Network) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "scriptpubkey".to_string(),
        Value::String(encode_hex(script_pubkey)),
    );
    obj.insert(
        "scriptpubkey_type".to_string(),
        Value::String(esplora_script_type_name(script_pubkey).to_string()),
    );
    if let Some(addr) = script_pubkey_to_address(script_pubkey, network) {
        obj.insert("scriptpubkey_address".to_string(), Value::String(addr));
    }
    obj.insert("value".to_string(), json!(value));
    Value::Object(obj)
}

fn esplora_status_json(
    confirmed: bool,
    block_height: Option<i32>,
    block_hash: Option<Hash256>,
    block_time: Option<u32>,
) -> Value {
    if !confirmed {
        return json!({ "confirmed": false });
    }
    let mut map = serde_json::Map::new();
    map.insert("confirmed".to_string(), Value::Bool(true));
    if let Some(height) = block_height {
        map.insert("block_height".to_string(), json!(height));
    }
    if let Some(hash) = block_hash {
        map.insert(
            "block_hash".to_string(),
            Value::String(hash256_to_hex(&hash)),
        );
    }
    if let Some(time) = block_time {
        map.insert("block_time".to_string(), json!(time));
    }
    Value::Object(map)
}

fn format_esplora_tx<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    resolved: &ResolvedTx,
    block_cache: &mut HashMap<[u8; 16], Block>,
    block_reads_remaining: &mut usize,
    block_reads_done: &mut usize,
) -> Result<Value, QueryError> {
    let tx = &resolved.tx;
    let txid = tx
        .txid()
        .map_err(|err| QueryError::Internal(err.to_string()))?;
    let network = ctx.chain_params.network;

    let mut vin = Vec::with_capacity(tx.vin.len());
    let mut total_transparent_in = 0i64;
    let mut all_prevouts_resolved = true;
    let mut is_coinbase_tx = false;

    for (vin_idx, input) in tx.vin.iter().enumerate() {
        let is_coinbase = input.prevout.hash == [0u8; 32] && input.prevout.index == u32::MAX;
        if is_coinbase {
            is_coinbase_tx = true;
            vin.push(json!({
                "txid": hash256_to_hex(&input.prevout.hash),
                "vout": input.prevout.index,
                "prevout": Value::Null,
                "scriptsig": encode_hex(&input.script_sig),
                "is_coinbase": true,
                "sequence": input.sequence,
            }));
            continue;
        }

        let prevout_data: Option<(Vec<u8>, i64)> = if vin_idx < MAX_PREVOUT_LOOKUPS_PER_TX {
            resolve_input_prevout(
                ctx,
                &input.prevout,
                block_cache,
                block_reads_remaining,
                block_reads_done,
            )
        } else {
            None
        };

        let prevout_json = match prevout_data {
            Some((script_pubkey, value)) => {
                total_transparent_in = total_transparent_in.saturating_add(value);
                esplora_vout_json(&script_pubkey, value, network)
            }
            None => {
                all_prevouts_resolved = false;
                Value::Null
            }
        };

        vin.push(json!({
            "txid": hash256_to_hex(&input.prevout.hash),
            "vout": input.prevout.index,
            "prevout": prevout_json,
            "scriptsig": encode_hex(&input.script_sig),
            "is_coinbase": false,
            "sequence": input.sequence,
        }));
    }

    let mut vout = Vec::with_capacity(tx.vout.len());
    let mut total_transparent_out = 0i64;
    for output in &tx.vout {
        total_transparent_out = total_transparent_out.saturating_add(output.value);
        vout.push(esplora_vout_json(
            &output.script_pubkey,
            output.value,
            network,
        ));
    }

    let fee = if is_coinbase_tx {
        0i64
    } else if let Some(mp_fee) = resolved.mempool_fee {
        mp_fee.max(0)
    } else if all_prevouts_resolved {
        let mut total_in = total_transparent_in;
        let mut total_out = total_transparent_out;
        if tx.value_balance >= 0 {
            total_in = total_in.saturating_add(tx.value_balance);
        } else {
            total_out = total_out.saturating_add(tx.value_balance.saturating_abs());
        }
        for js in &tx.join_splits {
            total_in = total_in.saturating_add(js.vpub_new);
            total_out = total_out.saturating_add(js.vpub_old);
        }
        total_in.saturating_sub(total_out).max(0)
    } else {
        0i64
    };

    let size = resolved.raw.len();
    let weight = size.saturating_mul(4);
    let status = esplora_status_json(
        resolved.confirmed,
        resolved.block_height,
        resolved.block_hash,
        resolved.block_time,
    );

    Ok(json!({
        "txid": hash256_to_hex(&txid),
        "version": tx.version,
        "locktime": tx.lock_time,
        "vin": vin,
        "vout": vout,
        "size": size,
        "weight": weight,
        "fee": fee,
        "status": status,
    }))
}

fn resolve_input_prevout<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    outpoint: &OutPoint,
    block_cache: &mut HashMap<[u8; 16], Block>,
    block_reads_remaining: &mut usize,
    block_reads_done: &mut usize,
) -> Option<(Vec<u8>, i64)> {
    if let Ok(Some(entry)) = ctx.chainstate.utxo_entry(outpoint) {
        return Some((entry.script_pubkey, entry.value));
    }
    if let Ok(guard) = ctx.mempool.lock() {
        if let Some(prev) = guard.prevout(outpoint) {
            return Some((prev.script_pubkey, prev.value));
        }
    }
    if !ctx.chainstate.index_ready(SecondaryIndex::Tx) {
        return None;
    }
    let location = ctx.chainstate.tx_location(&outpoint.hash).ok()??;
    let cache_key = location.block.encode();
    if let std::collections::hash_map::Entry::Vacant(slot) = block_cache.entry(cache_key) {
        if *block_reads_remaining == 0 {
            return None;
        }
        *block_reads_remaining -= 1;
        *block_reads_done = block_reads_done.saturating_add(1);
        let bytes = ctx.chainstate.read_block(location.block).ok()?;
        let block = Block::consensus_decode(&bytes).ok()?;
        slot.insert(block);
    }
    let block = block_cache.get(&cache_key)?;
    let prev_tx = block.transactions.get(location.index as usize)?;
    let output = prev_tx.vout.get(outpoint.index as usize)?;
    Some((output.script_pubkey.clone(), output.value))
}

fn format_esplora_utxos<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    scripthash: &[u8; 32],
) -> Result<Value, QueryError> {
    let utxos = query_scripthash_utxos(ctx, scripthash)?;
    let mut height_meta: HashMap<i32, (Hash256, u32)> = HashMap::new();
    let mut rows = Vec::with_capacity(utxos.len());

    for utxo in utxos {
        let status = if utxo.confirmed {
            let height = utxo.height as i32;
            let meta = if let Some(&cached) = height_meta.get(&height) {
                Some(cached)
            } else if let Some(block_hash) = ctx
                .chainstate
                .height_hash(height)
                .map_err(|err| QueryError::Internal(err.to_string()))?
            {
                let block_time = ctx
                    .chainstate
                    .header_entry(&block_hash)
                    .map_err(|err| QueryError::Internal(err.to_string()))?
                    .map(|e| e.time)
                    .unwrap_or(0);
                height_meta.insert(height, (block_hash, block_time));
                Some((block_hash, block_time))
            } else {
                None
            };
            match meta {
                Some((hash, time)) => {
                    esplora_status_json(true, Some(height), Some(hash), Some(time))
                }
                None => esplora_status_json(true, Some(height), None, None),
            }
        } else {
            esplora_status_json(false, None, None, None)
        };

        rows.push(json!({
            "txid": hash256_to_hex(&utxo.txid),
            "vout": utxo.vout,
            "status": status,
            "value": utxo.value,
        }));
    }

    Ok(Value::Array(rows))
}

fn format_esplora_address_txs<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    scripthash: &[u8; 32],
    block_reads_done: &mut usize,
) -> Result<Value, QueryError> {
    require_address_index(ctx.chainstate.as_ref())?;

    let confirmed_utxos = collect_confirmed_utxos(ctx.chainstate.as_ref(), scripthash)?;
    let mempool_view =
        scan_mempool_for_scripthash(ctx.mempool.as_ref(), scripthash, &confirmed_utxos)?;

    let mut out = Vec::new();
    let mut shared_block_cache: HashMap<[u8; 16], Block> = HashMap::new();
    let mut block_reads_remaining = MAX_ESPLORA_ADDRESS_TXS_BLOCK_READS;

    // Unconfirmed mempool transactions first (most recent first, capped).
    let mut mp_txs = mempool_view.mempool_txs;
    mp_txs.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
    for (txid, _height, _fee, _time) in mp_txs.into_iter().take(MAX_ESPLORA_ADDRESS_MEMPOOL_TXS) {
        let resolved = {
            let guard = ctx
                .mempool
                .lock()
                .map_err(|_| QueryError::Internal("mempool lock poisoned".to_string()))?;
            guard.get(&txid).map(|entry| ResolvedTx {
                tx: entry.tx.clone(),
                raw: entry.raw.clone(),
                confirmed: false,
                block_height: None,
                block_hash: None,
                block_time: None,
                mempool_fee: Some(entry.fee),
            })
        };
        if let Some(resolved) = resolved {
            out.push(format_esplora_tx(
                ctx,
                &resolved,
                &mut shared_block_cache,
                &mut block_reads_remaining,
                block_reads_done,
            )?);
        }
    }

    // Confirmed transactions (newest block first, bounded stream retaining at most
    // MAX_ESPLORA_ADDRESS_CONFIRMED_TXS while rejecting addresses exceeding MAX_SCRIPTHASH_HISTORY_ITEMS).
    let index_key = index_key_from_scripthash(scripthash);
    let mut recent_confirmed: BTreeSet<(u32, u32, Hash256)> = BTreeSet::new();
    let mut last_tx: Option<(u32, u32, Hash256)> = None;
    let mut distinct_txs = 0usize;
    let mut scanned_deltas = 0usize;
    let mut limit_exceeded = false;
    let mut visitor = |delta: fluxd_chainstate::address_deltas::AddressDeltaEntry| {
        scanned_deltas = scanned_deltas.saturating_add(1);
        if scanned_deltas > MAX_SCRIPTHASH_DELTA_SCAN {
            limit_exceeded = true;
            return Err(StoreError::Backend(String::new()));
        }
        let key = (delta.height, delta.tx_index, delta.txid);
        if last_tx != Some(key) {
            distinct_txs = distinct_txs.saturating_add(1);
            if distinct_txs > MAX_SCRIPTHASH_HISTORY_ITEMS {
                limit_exceeded = true;
                return Err(StoreError::Backend(String::new()));
            }
            last_tx = Some(key);
            recent_confirmed.insert(key);
            if recent_confirmed.len() > MAX_ESPLORA_ADDRESS_CONFIRMED_TXS {
                let _ = recent_confirmed.pop_first();
            }
        }
        Ok(())
    };
    let scan_res = ctx
        .chainstate
        .for_each_address_delta_by_script_hash(&index_key, &mut visitor);
    if limit_exceeded {
        return Err(QueryError::LimitExceeded(format!(
            "scripthash history exceeds server limit of {MAX_SCRIPTHASH_HISTORY_ITEMS} transactions"
        )));
    }
    scan_res.map_err(|err| QueryError::Internal(err.to_string()))?;

    let mut height_to_loc: HashMap<i32, (Hash256, [u8; 16])> = HashMap::new();
    for (height_u32, tx_index, _txid) in recent_confirmed.into_iter().rev() {
        let height = height_u32 as i32;
        let (block_hash, loc_key) = if let Some(&cached) = height_to_loc.get(&height) {
            cached
        } else {
            let Some(block_hash) = ctx
                .chainstate
                .height_hash(height)
                .map_err(|err| QueryError::Internal(err.to_string()))?
            else {
                continue;
            };
            let Some(loc) = ctx
                .chainstate
                .block_location(&block_hash)
                .map_err(|err| QueryError::Internal(err.to_string()))?
            else {
                continue;
            };
            let loc_key = loc.encode();
            if let std::collections::hash_map::Entry::Vacant(slot) =
                shared_block_cache.entry(loc_key)
            {
                if block_reads_remaining == 0 {
                    break;
                }
                block_reads_remaining -= 1;
                *block_reads_done = block_reads_done.saturating_add(1);
                let block_bytes = ctx
                    .chainstate
                    .read_block(loc)
                    .map_err(|err| QueryError::Internal(err.to_string()))?;
                let block = Block::consensus_decode(&block_bytes)
                    .map_err(|err| QueryError::Internal(format!("block decode failed: {err}")))?;
                slot.insert(block);
            }
            height_to_loc.insert(height, (block_hash, loc_key));
            (block_hash, loc_key)
        };

        let resolved = {
            let Some(block) = shared_block_cache.get(&loc_key) else {
                continue;
            };
            let Some(tx) = block.transactions.get(tx_index as usize) else {
                continue;
            };
            let raw = tx
                .consensus_encode()
                .map_err(|err| QueryError::Internal(err.to_string()))?;
            ResolvedTx {
                tx: tx.clone(),
                raw,
                confirmed: true,
                block_height: Some(height),
                block_hash: Some(block_hash),
                block_time: Some(block.header.time),
                mempool_fee: None,
            }
        };
        out.push(format_esplora_tx(
            ctx,
            &resolved,
            &mut shared_block_cache,
            &mut block_reads_remaining,
            block_reads_done,
        )?);
    }

    Ok(Value::Array(out))
}

fn esplora_stats_json(stats: &AddressStats) -> Value {
    json!({
        "funded_txo_count": stats.funded_txo_count,
        "funded_txo_sum": stats.funded_txo_sum,
        "spent_txo_count": stats.spent_txo_count,
        "spent_txo_sum": stats.spent_txo_sum,
        "tx_count": stats.tx_count,
    })
}

/// Dispatches an Esplora-compatible REST request.
///
/// `sub_path` is the path relative to the Esplora mount point (e.g., `/blocks/tip/height`,
/// `/tx/<txid>`, `/address/<addr>/utxo`, `/tx`).
pub fn handle_esplora_route<S: KeyValueStore>(
    method: &str,
    sub_path: &str,
    body: &[u8],
    ctx: &ElectrumContext<S>,
) -> EsploraResponse {
    handle_esplora_route_with_work(method, sub_path, body, ctx).0
}

pub(crate) fn handle_esplora_route_with_work<S: KeyValueStore>(
    method: &str,
    sub_path: &str,
    body: &[u8],
    ctx: &ElectrumContext<S>,
) -> (EsploraResponse, usize) {
    let normalized = sub_path.trim_end_matches('/');
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    let mut block_reads_done = 0usize;

    let resp = match (method, segments.as_slice()) {
        ("GET", ["blocks", "tip", "height"]) => match ctx.chainstate.best_block() {
            Ok(Some(tip)) => EsploraResponse::ok_text(tip.height.to_string()),
            Ok(None) => EsploraResponse::not_found("no tip block"),
            Err(err) => EsploraResponse::internal_error(err.to_string()),
        },
        ("GET", ["blocks", "tip", "hash"]) => match ctx.chainstate.best_block() {
            Ok(Some(tip)) => EsploraResponse::ok_text(hash256_to_hex(&tip.hash)),
            Ok(None) => EsploraResponse::not_found("no tip block"),
            Err(err) => EsploraResponse::internal_error(err.to_string()),
        },
        ("GET", ["block-height", height_str]) => {
            let Ok(height) = height_str.parse::<i32>() else {
                return (EsploraResponse::bad_request("invalid block height"), 0);
            };
            if height < 0 {
                return (EsploraResponse::bad_request("invalid block height"), 0);
            }
            match ctx.chainstate.height_hash(height) {
                Ok(Some(hash)) => EsploraResponse::ok_text(hash256_to_hex(&hash)),
                Ok(None) => EsploraResponse::not_found("block not found"),
                Err(err) => EsploraResponse::internal_error(err.to_string()),
            }
        }
        ("GET", ["block", hash_hex]) => {
            let hash = match parse_strict_hash256(hash_hex) {
                Ok(h) => h,
                Err(_) => return (EsploraResponse::bad_request("invalid block hash"), 0),
            };
            block_reads_done = 1;
            match build_esplora_block_json(ctx, &hash) {
                Ok(val) => EsploraResponse::ok_json(&val),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["tx", txid_hex]) => {
            let txid = match parse_strict_hash256(txid_hex) {
                Ok(h) => h,
                Err(_) => return (EsploraResponse::bad_request("invalid txid"), 0),
            };
            let mut block_cache: HashMap<[u8; 16], Block> = HashMap::new();
            let mut remaining = MAX_ESPLORA_TX_BLOCK_READS;
            match lookup_transaction(ctx, &txid).and_then(|res| {
                if res.confirmed {
                    block_reads_done = block_reads_done.saturating_add(1);
                }
                format_esplora_tx(
                    ctx,
                    &res,
                    &mut block_cache,
                    &mut remaining,
                    &mut block_reads_done,
                )
            }) {
                Ok(val) => EsploraResponse::ok_json(&val),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["tx", txid_hex, "hex"]) => {
            let txid = match parse_strict_hash256(txid_hex) {
                Ok(h) => h,
                Err(_) => return (EsploraResponse::bad_request("invalid txid"), 0),
            };
            match lookup_transaction(ctx, &txid) {
                Ok(resolved) => {
                    if resolved.confirmed {
                        block_reads_done = 1;
                    }
                    EsploraResponse::ok_text(encode_hex(&resolved.raw))
                }
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["tx", txid_hex, "status"]) => {
            let txid = match parse_strict_hash256(txid_hex) {
                Ok(h) => h,
                Err(_) => return (EsploraResponse::bad_request("invalid txid"), 0),
            };
            match lookup_transaction(ctx, &txid) {
                Ok(resolved) => {
                    if resolved.confirmed {
                        block_reads_done = 1;
                    }
                    EsploraResponse::ok_json(&esplora_status_json(
                        resolved.confirmed,
                        resolved.block_height,
                        resolved.block_hash,
                        resolved.block_time,
                    ))
                }
                Err(err) => err.to_esplora_response(),
            }
        }
        ("POST", ["tx"]) => {
            let Ok(raw_hex) = std::str::from_utf8(body) else {
                return (
                    EsploraResponse::bad_request("request body must be UTF-8 hex"),
                    0,
                );
            };
            match broadcast_raw_tx_hex(ctx, raw_hex) {
                Ok(txid) => EsploraResponse::ok_text(hash256_to_hex(&txid)),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["address", address]) => {
            let script = match address_to_script_pubkey(address, ctx.chain_params.network) {
                Ok(s) => s,
                Err(_) => return (EsploraResponse::bad_request("invalid address"), 0),
            };
            let sh = scripthash_from_script_pubkey(&script);
            match query_scripthash_stats(ctx, &sh) {
                Ok((chain_stats, mempool_stats)) => EsploraResponse::ok_json(&json!({
                    "address": address,
                    "chain_stats": esplora_stats_json(&chain_stats),
                    "mempool_stats": esplora_stats_json(&mempool_stats),
                })),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["address", address, "utxo"]) => {
            let script = match address_to_script_pubkey(address, ctx.chain_params.network) {
                Ok(s) => s,
                Err(_) => return (EsploraResponse::bad_request("invalid address"), 0),
            };
            let sh = scripthash_from_script_pubkey(&script);
            match format_esplora_utxos(ctx, &sh) {
                Ok(val) => EsploraResponse::ok_json(&val),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["address", address, "txs"]) => {
            let script = match address_to_script_pubkey(address, ctx.chain_params.network) {
                Ok(s) => s,
                Err(_) => return (EsploraResponse::bad_request("invalid address"), 0),
            };
            let sh = scripthash_from_script_pubkey(&script);
            match format_esplora_address_txs(ctx, &sh, &mut block_reads_done) {
                Ok(val) => EsploraResponse::ok_json(&val),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["scripthash", sh_hex]) => {
            let sh = match parse_electrum_scripthash(sh_hex) {
                Ok(h) => h,
                Err(_) => return (EsploraResponse::bad_request("invalid scripthash"), 0),
            };
            match query_scripthash_stats(ctx, &sh) {
                Ok((chain_stats, mempool_stats)) => EsploraResponse::ok_json(&json!({
                    "scripthash": sh_hex.to_ascii_lowercase(),
                    "chain_stats": esplora_stats_json(&chain_stats),
                    "mempool_stats": esplora_stats_json(&mempool_stats),
                })),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["scripthash", sh_hex, "utxo"]) => {
            let sh = match parse_electrum_scripthash(sh_hex) {
                Ok(h) => h,
                Err(_) => return (EsploraResponse::bad_request("invalid scripthash"), 0),
            };
            match format_esplora_utxos(ctx, &sh) {
                Ok(val) => EsploraResponse::ok_json(&val),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["scripthash", sh_hex, "txs"]) => {
            let sh = match parse_electrum_scripthash(sh_hex) {
                Ok(h) => h,
                Err(_) => return (EsploraResponse::bad_request("invalid scripthash"), 0),
            };
            match format_esplora_address_txs(ctx, &sh, &mut block_reads_done) {
                Ok(val) => EsploraResponse::ok_json(&val),
                Err(err) => err.to_esplora_response(),
            }
        }
        ("GET", ["fee-estimates"]) => {
            let Ok(guard) = ctx.fee_estimator.lock() else {
                return (
                    EsploraResponse::internal_error("fee estimator lock poisoned"),
                    0,
                );
            };
            let mut map = serde_json::Map::new();
            for target in [1u32, 2, 3, 4, 5, 6, 10, 12, 20, 25] {
                if let Some(zat_per_kb) = guard.estimate_fee_per_kb(target) {
                    let sat_per_vb = (zat_per_kb as f64) / 1000.0;
                    map.insert(target.to_string(), json!(sat_per_vb));
                }
            }
            EsploraResponse::ok_json(&Value::Object(map))
        }
        ("GET", ["mempool"]) => {
            let Ok(guard) = ctx.mempool.lock() else {
                return (EsploraResponse::internal_error("mempool lock poisoned"), 0);
            };
            let count = guard.size();
            let vsize = guard.bytes();
            let total_fee: i64 = guard.entries().fold(0i64, |acc, entry| {
                acc.saturating_add(entry.modified_fee().max(0))
            });
            let fee_histogram: Vec<Value> = compute_fee_histogram(&guard)
                .into_iter()
                .map(|(rate, bytes)| json!([rate, bytes]))
                .collect();
            EsploraResponse::ok_json(&json!({
                "count": count,
                "vsize": vsize,
                "total_fee": total_fee,
                "fee_histogram": fee_histogram,
            }))
        }
        (_, ["tx"]) => EsploraResponse::method_not_allowed("method not allowed"),
        _ => EsploraResponse::not_found("esplora endpoint not found"),
    };
    (resp, block_reads_done)
}

fn build_esplora_block_json<S: KeyValueStore>(
    ctx: &ElectrumContext<S>,
    hash: &Hash256,
) -> Result<Value, QueryError> {
    let entry = ctx
        .chainstate
        .header_entry(hash)
        .map_err(|err| QueryError::Internal(err.to_string()))?
        .ok_or_else(|| QueryError::NotFound("block not found".to_string()))?;
    let header_bytes = load_header_bytes(ctx.chainstate.as_ref(), hash)?
        .ok_or_else(|| QueryError::NotFound("block header unavailable".to_string()))?;
    let header = BlockHeader::consensus_decode(&header_bytes)
        .map_err(|err| QueryError::Internal(format!("header decode failed: {err}")))?;

    let (tx_count, size) = match ctx
        .chainstate
        .block_location(hash)
        .map_err(|err| QueryError::Internal(err.to_string()))?
    {
        Some(loc) => match ctx.chainstate.read_block(loc) {
            Ok(bytes) => {
                let len = bytes.len();
                let count = Block::consensus_decode(&bytes)
                    .map(|b| b.transactions.len())
                    .unwrap_or(0);
                (count, len)
            }
            Err(_) => (0, header_bytes.len()),
        },
        None => (0, header_bytes.len()),
    };

    let mediantime = compute_median_time_past(ctx.chainstate.as_ref(), hash)?;
    let difficulty =
        rpc::difficulty_from_bits(header.bits, ctx.chain_params.as_ref()).unwrap_or(0.0);
    let previousblockhash = if entry.height > 0 {
        Value::String(hash256_to_hex(&entry.prev_hash))
    } else {
        Value::Null
    };
    let nonce = if header.is_pon() {
        Value::Null
    } else {
        Value::String(hash256_to_hex(&header.nonce))
    };

    Ok(json!({
        "id": hash256_to_hex(hash),
        "height": entry.height,
        "version": header.version,
        "timestamp": header.time,
        "tx_count": tx_count,
        "size": size,
        "weight": size.saturating_mul(4),
        "merkle_root": hash256_to_hex(&header.merkle_root),
        "previousblockhash": previousblockhash,
        "mediantime": mediantime,
        "nonce": nonce,
        "bits": header.bits,
        "difficulty": difficulty,
    }))
}

/// Starts an optional standalone Esplora-compatible HTTP REST server (`--esplora-addr`).
pub async fn serve_esplora<S: KeyValueStore + Send + Sync + 'static>(
    addr: SocketAddr,
    ctx: Arc<ElectrumContext<S>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|err| format!("esplora bind failed on {addr}: {err}"))?;
    let bound_addr = listener.local_addr().unwrap_or(addr);
    log_info!("Esplora REST API listening on http://{bound_addr}");
    serve_esplora_with_listener(listener, ctx, shutdown).await
}

/// Runs the standalone Esplora HTTP server on a pre-bound [`TcpListener`].
pub async fn serve_esplora_with_listener<S: KeyValueStore + Send + Sync + 'static>(
    listener: TcpListener,
    ctx: Arc<ElectrumContext<S>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let bound_addr = listener
        .local_addr()
        .map_err(|err| format!("esplora local_addr failed: {err}"))?;
    let conn_limit = Arc::new(Semaphore::new(MAX_ESPLORA_CONNECTIONS));
    let ip_conn_tracker = Arc::new(PerIpConnTracker::new(MAX_ESPLORA_CONNS_PER_IP));
    let ip_cost_tracker = Arc::new(PerIpCostTracker::new(
        ESPLORA_IP_COST_BUCKET_MAX,
        ESPLORA_IP_COST_REFILL_PER_SEC,
    ));

    loop {
        let (stream, remote_addr) = tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        log_warn!("esplora accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                }
            }
        };
        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let client_ip = canonical_ip(remote_addr.ip());
        let Some(ip_permit) = PerIpConnPermit::try_acquire(Arc::clone(&ip_conn_tracker), client_ip)
        else {
            log_debug!(
                "refusing esplora connection from {}: per-IP limit ({}) reached",
                client_ip,
                MAX_ESPLORA_CONNS_PER_IP
            );
            drop(permit);
            drop(stream);
            continue;
        };
        let ctx = Arc::clone(&ctx);
        let ip_cost_tracker = Arc::clone(&ip_cost_tracker);
        tokio::spawn(async move {
            let _permit = permit;
            let _ip_permit = ip_permit;
            if let Err(err) =
                handle_esplora_http_connection(stream, client_ip, bound_addr, ctx, ip_cost_tracker)
                    .await
            {
                log_debug!("esplora connection error: {err}");
            }
        });
    }

    Ok(())
}

async fn handle_esplora_http_connection<S: KeyValueStore + Send + Sync + 'static>(
    mut stream: TcpStream,
    client_ip: IpAddr,
    bound_addr: SocketAddr,
    ctx: Arc<ElectrumContext<S>>,
    ip_cost_tracker: Arc<PerIpCostTracker>,
) -> Result<(), String> {
    let parsed = match read_http_request_bounded(
        &mut stream,
        MAX_ESPLORA_HEADER_BYTES,
        MAX_ESPLORA_TX_BODY_BYTES,
        ESPLORA_IO_TIMEOUT,
    )
    .await?
    {
        HttpReadOutcome::Empty => return Ok(()),
        HttpReadOutcome::Error(resp) => {
            let bytes = format_http_response(&resp);
            let _ = tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.write_all(&bytes)).await;
            return Ok(());
        }
        HttpReadOutcome::Request(req) => req,
    };

    if let Err((status, message)) =
        crate::dashboard::validate_dashboard_host_header(parsed.host.as_deref(), bound_addr)
    {
        let bytes = format_http_response(&EsploraResponse {
            status,
            content_type: "text/plain; charset=utf-8",
            body: message.to_string(),
        });
        let _ = tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.write_all(&bytes)).await;
        return Ok(());
    }

    if parsed.method.eq_ignore_ascii_case("POST") {
        if let Err((status, message)) = validate_esplora_post_csrf(
            parsed.origin.as_deref(),
            parsed.sec_fetch_site.as_deref(),
            parsed.host.as_deref(),
            bound_addr,
        ) {
            let bytes = format_http_response(&EsploraResponse {
                status,
                content_type: "text/plain; charset=utf-8",
                body: message.to_string(),
            });
            let _ = tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.write_all(&bytes)).await;
            let _ = tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.shutdown()).await;
            return Ok(());
        }
    }

    let stripped = if parsed.path == "/esplora" || parsed.path == "/api" {
        "/".to_string()
    } else if let Some(rest) = parsed.path.strip_prefix("/esplora/") {
        format!("/{rest}")
    } else if let Some(rest) = parsed.path.strip_prefix("/api/") {
        format!("/{rest}")
    } else {
        parsed.path.clone()
    };
    let cost = esplora_route_cost(&parsed.method, &stripped);
    if !ip_cost_tracker.try_consume_at(client_ip, cost, Instant::now()) {
        let bytes = format_http_response(&EsploraResponse::too_many_requests(
            "rate limit exceeded; slow down requests",
        ));
        let _ = tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.write_all(&bytes)).await;
        let _ = tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.shutdown()).await;
        return Ok(());
    }
    let method = parsed.method;
    let body = parsed.body;
    let (resp, block_reads) = tokio::task::spawn_blocking(move || {
        handle_esplora_route_with_work(&method, &stripped, &body, ctx.as_ref())
    })
    .await
    .unwrap_or_else(|err| {
        (
            EsploraResponse::internal_error(format!("esplora task failed: {err}")),
            0,
        )
    });
    if block_reads > 0 {
        ip_cost_tracker.debit_at(client_ip, (block_reads as f64) * 2.0, Instant::now());
    }

    let bytes = format_http_response(&resp);
    tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.write_all(&bytes))
        .await
        .map_err(|_| "esplora write timed out".to_string())?
        .map_err(|err| err.to_string())?;
    let _ = tokio::time::timeout(ESPLORA_IO_TIMEOUT, stream.shutdown()).await;
    Ok(())
}

pub(crate) fn validate_esplora_post_csrf(
    origin: Option<&str>,
    sec_fetch_site: Option<&str>,
    host: Option<&str>,
    bound_addr: SocketAddr,
) -> Result<(), (&'static str, &'static str)> {
    if let Some(site) = sec_fetch_site {
        if site.trim().eq_ignore_ascii_case("cross-site") {
            return Err(("403 Forbidden", "cross-site request rejected"));
        }
    }
    if let Some(raw_origin) = origin {
        let trimmed = raw_origin.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
            return Err(("403 Forbidden", "cross-site origin rejected"));
        }
        let authority = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("https://"))
            .and_then(|rest| rest.split(['/', '?', '#']).next())
            .filter(|a| !a.is_empty())
            .ok_or(("403 Forbidden", "invalid Origin header"))?;
        if crate::dashboard::validate_dashboard_host_header(Some(authority), bound_addr).is_err() {
            return Err(("403 Forbidden", "cross-site origin rejected"));
        }
        if let Some(host_val) = host {
            if !authority.eq_ignore_ascii_case(host_val.trim()) {
                return Err(("403 Forbidden", "cross-origin request rejected"));
            }
        }
    }
    Ok(())
}

pub(crate) struct ParsedHttpRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) origin: Option<String>,
    pub(crate) sec_fetch_site: Option<String>,
    pub(crate) attach_token: Option<zeroize::Zeroizing<String>>,
    pub(crate) body: Vec<u8>,
}

pub(crate) enum HttpReadOutcome {
    Empty,
    Error(EsploraResponse),
    Request(ParsedHttpRequest),
}

pub(crate) async fn read_http_request_bounded(
    stream: &mut TcpStream,
    max_header_bytes: usize,
    max_body_bytes: usize,
    timeout: Duration,
) -> Result<HttpReadOutcome, String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + timeout;

    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            if pos > max_header_bytes {
                return Ok(HttpReadOutcome::Error(EsploraResponse {
                    status: "431 Request Header Fields Too Large",
                    content_type: "text/plain; charset=utf-8",
                    body: "headers too large".to_string(),
                }));
            }
            break pos;
        }
        if buffer.len() >= max_header_bytes + 4 {
            return Ok(HttpReadOutcome::Error(EsploraResponse {
                status: "431 Request Header Fields Too Large",
                content_type: "text/plain; charset=utf-8",
                body: "headers too large".to_string(),
            }));
        }
        let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .map_err(|_| "http read timed out".to_string())?
            .map_err(|err| err.to_string())?;
        if read == 0 {
            if buffer.is_empty() {
                return Ok(HttpReadOutcome::Empty);
            }
            return Ok(HttpReadOutcome::Error(EsploraResponse::bad_request(
                "incomplete HTTP request",
            )));
        }
        let max_initial_buf = max_header_bytes
            .saturating_add(4)
            .saturating_add(max_body_bytes.min(chunk.len()));
        let allowed = max_initial_buf.saturating_sub(buffer.len());
        buffer.extend_from_slice(&chunk[..read.min(allowed)]);
    };

    let header_bytes = &buffer[..header_end];
    let header_text = String::from_utf8_lossy(header_bytes);
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let raw_path = parts.next().unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (raw_path.to_string(), None),
    };

    let mut host: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut sec_fetch_site: Option<String> = None;
    let mut attach_token: Option<zeroize::Zeroizing<String>> = None;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("host") {
                host = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("origin") {
                origin = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("sec-fetch-site") {
                sec_fetch_site = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("x-fluxd-attach-token") {
                attach_token = Some(zeroize::Zeroizing::new(val.to_string()));
            } else if key.eq_ignore_ascii_case("content-length") {
                match val.parse::<usize>() {
                    Ok(len) => content_length = Some(len),
                    Err(_) => {
                        return Ok(HttpReadOutcome::Error(EsploraResponse::bad_request(
                            "invalid Content-Length header",
                        )));
                    }
                }
            }
        }
    }

    let body_start = header_end + 4;
    let mut body = Vec::new();
    if let Some(expected_len) = content_length {
        if expected_len > max_body_bytes {
            return Ok(HttpReadOutcome::Error(EsploraResponse {
                status: "413 Payload Too Large",
                content_type: "text/plain; charset=utf-8",
                body: format!("request body exceeds {max_body_bytes} byte limit"),
            }));
        }
        body.reserve(expected_len);
        let already = &buffer[body_start..];
        let take = already.len().min(expected_len);
        body.extend_from_slice(&already[..take]);

        while body.len() < expected_len {
            let remaining = expected_len - body.len();
            let to_read = remaining.min(chunk.len());
            let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk[..to_read]))
                .await
                .map_err(|_| "http body read timed out".to_string())?
                .map_err(|err| err.to_string())?;
            if read == 0 {
                return Ok(HttpReadOutcome::Error(EsploraResponse::bad_request(
                    "truncated HTTP request body",
                )));
            }
            body.extend_from_slice(&chunk[..read]);
        }
    } else if method.eq_ignore_ascii_case("POST") {
        let already = &buffer[body_start..];
        if already.len() > max_body_bytes {
            return Ok(HttpReadOutcome::Error(EsploraResponse {
                status: "413 Payload Too Large",
                content_type: "text/plain; charset=utf-8",
                body: format!("request body exceeds {max_body_bytes} byte limit"),
            }));
        }
        if already.is_empty() {
            return Ok(HttpReadOutcome::Error(EsploraResponse {
                status: "411 Length Required",
                content_type: "text/plain; charset=utf-8",
                body: "Content-Length header is required".to_string(),
            }));
        }
        body.extend_from_slice(already);
    }

    Ok(HttpReadOutcome::Request(ParsedHttpRequest {
        method,
        path,
        query,
        host,
        origin,
        sec_fetch_site,
        attach_token,
        body,
    }))
}

fn format_http_response(resp: &EsploraResponse) -> Vec<u8> {
    let mut header = String::new();
    header.push_str("HTTP/1.1 ");
    header.push_str(resp.status);
    header.push_str("\r\nContent-Type: ");
    header.push_str(resp.content_type);
    header.push_str(
        "\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\nContent-Length: ",
    );
    header.push_str(&resp.body.len().to_string());
    header.push_str("\r\n\r\n");
    let mut bytes = header.into_bytes();
    bytes.extend_from_slice(resp.body.as_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use fluxd_chainstate::flatfiles::FlatFileStore;
    use fluxd_chainstate::state::ChainStateOptions;
    use fluxd_consensus::params::{chain_params, Network};
    use fluxd_consensus::rewards::{
        block_subsidy, exchange_fund_amount, foundation_fund_amount, swap_pool_amount,
    };
    use fluxd_primitives::block::{Block, BlockHeader, CURRENT_VERSION};
    use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
    use fluxd_storage::memory::MemoryStore;
    use fluxd_storage::WriteBatch;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_test_dir(tag: &str) -> PathBuf {
        let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fluxd-electrum-test-{}-{}-{id}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    fn p2pkh_script(pubkey_hash: [u8; 20]) -> Vec<u8> {
        let mut script = Vec::with_capacity(25);
        script.extend_from_slice(&[0x76, 0xa9, 0x14]);
        script.extend_from_slice(&pubkey_hash);
        script.extend_from_slice(&[0x88, 0xac]);
        script
    }

    struct TestFixture {
        ctx: Arc<ElectrumContext<MemoryStore>>,
        data_dir: PathBuf,
        address_a: String,
        script_a: Vec<u8>,
        scripthash_a: String,
        address_b: String,
        scripthash_b: String,
        coinbase_txid: Hash256,
        spend_txid: Hash256,
        block2_hash: Hash256,
        coinbase_value: i64,
    }

    fn build_regtest_coinbase(
        height: i32,
        miner_script: Vec<u8>,
        extra_fees: i64,
        params: &ChainParams,
    ) -> Transaction {
        let miner_value = block_subsidy(height, &params.consensus) + extra_fees;
        let exchange_amount = exchange_fund_amount(height, &params.funding);
        let foundation_amount = foundation_fund_amount(height, &params.funding);
        let swap_amount = swap_pool_amount(height as i64, &params.swap_pool);

        let mut vout = vec![TxOut {
            value: miner_value,
            script_pubkey: miner_script,
        }];
        if exchange_amount > 0 {
            let script = address_to_script_pubkey(params.funding.exchange_address, params.network)
                .expect("exchange address script");
            vout.push(TxOut {
                value: exchange_amount,
                script_pubkey: script,
            });
        }
        if foundation_amount > 0 {
            let script =
                address_to_script_pubkey(params.funding.foundation_address, params.network)
                    .expect("foundation address script");
            vout.push(TxOut {
                value: foundation_amount,
                script_pubkey: script,
            });
        }
        if swap_amount > 0 {
            let script = address_to_script_pubkey(params.swap_pool.address, params.network)
                .expect("swap pool address script");
            vout.push(TxOut {
                value: swap_amount,
                script_pubkey: script,
            });
        }

        let mut sig = vec![0x04];
        sig.extend_from_slice(&height.to_le_bytes());

        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: sig,
                sequence: u32::MAX,
            }],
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

    impl Drop for TestFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    fn build_regtest_fixture(options: ChainStateOptions) -> TestFixture {
        let data_dir = temp_test_dir("fixture");
        let blocks_dir = data_dir.join("blocks");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&blocks_dir, 16 * 1024 * 1024).expect("blocks flatfile");
        let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", 16 * 1024 * 1024)
            .expect("undo flatfile");
        let chainstate = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            store, blocks, undo, 10_000, options,
        ));
        let params = Arc::new(chain_params(Network::Regtest));
        let flags = ValidationFlags::default();

        // Connect genesis block (height 0).
        let genesis = crate::build_genesis_block(params.as_ref()).expect("genesis block");
        let genesis_bytes = genesis.consensus_encode().expect("encode genesis");
        let mut header_batch = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&genesis.header),
                &params.consensus,
                &mut header_batch,
                false,
            )
            .expect("insert genesis header");
        chainstate
            .commit_batch(header_batch)
            .expect("commit genesis header");
        let batch = chainstate
            .connect_block(
                &genesis,
                0,
                params.as_ref(),
                &flags,
                true,
                None,
                None,
                Some(genesis_bytes.as_slice()),
                None,
            )
            .expect("connect genesis");
        chainstate.commit_batch(batch).expect("commit genesis");

        let script_a = p2pkh_script([0x11u8; 20]);
        let script_b = p2pkh_script([0x22u8; 20]);
        let address_a = script_pubkey_to_address(&script_a, params.network).expect("address a");
        let address_b = script_pubkey_to_address(&script_b, params.network).expect("address b");
        let scripthash_a = scripthash_hex_from_script_pubkey(&script_a);
        let scripthash_b = scripthash_hex_from_script_pubkey(&script_b);

        // Connect block 1 paying coinbase to script_a.
        let tip0 = chainstate.best_block().unwrap().unwrap();
        let tip0_entry = chainstate.header_entry(&tip0.hash).unwrap().unwrap();
        let height1 = 1;
        let time1 = tip0_entry
            .time
            .saturating_add(params.consensus.pow_target_spacing.max(1) as u32);
        let bits1 = chainstate
            .next_work_required_bits(&tip0.hash, height1, time1 as i64, &params.consensus)
            .unwrap();
        let coinbase_value = block_subsidy(height1, &params.consensus);
        let coinbase1 = build_regtest_coinbase(height1, script_a.clone(), 0, params.as_ref());
        let coinbase_txid = coinbase1.txid().unwrap();
        let header1 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: tip0.hash,
            merkle_root: coinbase_txid,
            final_sapling_root: chainstate.sapling_root().unwrap(),
            time: time1,
            bits: bits1,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let mut hb1 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header1),
                &params.consensus,
                &mut hb1,
                false,
            )
            .unwrap();
        chainstate.commit_batch(hb1).unwrap();
        let block1 = Block {
            header: header1,
            transactions: vec![coinbase1],
        };
        let block1_bytes = block1.consensus_encode().unwrap();
        let b1 = chainstate
            .connect_block(
                &block1,
                height1,
                params.as_ref(),
                &flags,
                true,
                None,
                None,
                Some(block1_bytes.as_slice()),
                None,
            )
            .unwrap();
        chainstate.commit_batch(b1).unwrap();

        // Connect 100 more blocks so block 1's coinbase matures, then build block 102 with 2 txs
        // (coinbase + spend from script_a -> script_b + change back to script_a).
        let mut cur_height = height1;
        for _step in 0..100 {
            let tip = chainstate.best_block().unwrap().unwrap();
            let tip_entry = chainstate.header_entry(&tip.hash).unwrap().unwrap();
            cur_height += 1;
            let time = tip_entry
                .time
                .saturating_add(params.consensus.pow_target_spacing.max(1) as u32);
            let bits = chainstate
                .next_work_required_bits(&tip.hash, cur_height, time as i64, &params.consensus)
                .unwrap();
            let cb_script = p2pkh_script([0x99u8; 20]);
            let cb = build_regtest_coinbase(cur_height, cb_script, 0, params.as_ref());
            let cb_txid = cb.txid().unwrap();
            let header = BlockHeader {
                version: CURRENT_VERSION,
                prev_block: tip.hash,
                merkle_root: cb_txid,
                final_sapling_root: chainstate.sapling_root().unwrap(),
                time,
                bits,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: OutPoint::null(),
                block_sig: Vec::new(),
            };
            let mut hb = WriteBatch::new();
            chainstate
                .insert_headers_batch_with_pow(
                    std::slice::from_ref(&header),
                    &params.consensus,
                    &mut hb,
                    false,
                )
                .unwrap();
            chainstate.commit_batch(hb).unwrap();
            let block = Block {
                header,
                transactions: vec![cb],
            };
            let bytes = block.consensus_encode().unwrap();
            let batch = chainstate
                .connect_block(
                    &block,
                    cur_height,
                    params.as_ref(),
                    &flags,
                    true,
                    None,
                    None,
                    Some(bytes.as_slice()),
                    None,
                )
                .unwrap();
            chainstate.commit_batch(batch).unwrap();
        }

        // Build multi-tx tip block (height 102) spending coinbase_txid:0 -> script_b (100_000) + script_a (rest - 1000 fee).
        let tip = chainstate.best_block().unwrap().unwrap();
        let tip_entry = chainstate.header_entry(&tip.hash).unwrap().unwrap();
        cur_height += 1;
        let time2 = tip_entry
            .time
            .saturating_add(params.consensus.pow_target_spacing.max(1) as u32);
        let bits2 = chainstate
            .next_work_required_bits(&tip.hash, cur_height, time2 as i64, &params.consensus)
            .unwrap();
        let spend_fee = 1_000i64;
        let send_to_b = 100_000i64;
        let change_to_a = coinbase_value - send_to_b - spend_fee;

        let cb2 = build_regtest_coinbase(
            cur_height,
            p2pkh_script([0x88u8; 20]),
            spend_fee,
            params.as_ref(),
        );
        let spend_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: coinbase_txid,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![
                TxOut {
                    value: send_to_b,
                    script_pubkey: script_b.clone(),
                },
                TxOut {
                    value: change_to_a,
                    script_pubkey: script_a.clone(),
                },
            ],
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
        let cb2_txid = cb2.txid().unwrap();
        let spend_txid = spend_tx.txid().unwrap();
        let (_, merkle_root) = compute_merkle_branch(&[cb2_txid, spend_txid], 1).unwrap();
        let header2 = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: tip.hash,
            merkle_root,
            final_sapling_root: chainstate.sapling_root().unwrap(),
            time: time2,
            bits: bits2,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let block2_hash = header2.hash();
        let mut hb2 = WriteBatch::new();
        chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&header2),
                &params.consensus,
                &mut hb2,
                false,
            )
            .unwrap();
        chainstate.commit_batch(hb2).unwrap();
        let block2 = Block {
            header: header2,
            transactions: vec![cb2, spend_tx],
        };
        let block2_bytes = block2.consensus_encode().unwrap();
        let skip_script_flags = ValidationFlags {
            check_script: false,
            ..Default::default()
        };
        let b2 = chainstate
            .connect_block(
                &block2,
                cur_height,
                params.as_ref(),
                &skip_script_flags,
                true,
                None,
                None,
                Some(block2_bytes.as_slice()),
                None,
            )
            .unwrap();
        chainstate.commit_batch(b2).unwrap();

        let mempool = Arc::new(Mutex::new(Mempool::new(32 * 1024 * 1024)));
        let mempool_policy = Arc::new(MempoolPolicy::standard(100, false));
        let mempool_metrics = Arc::new(MempoolMetrics::default());
        let fee_estimator = Arc::new(Mutex::new(FeeEstimator::new(100)));
        let (tx_announce, _) = broadcast::channel(64);
        let (block_announce, _) = broadcast::channel(64);

        let ctx = Arc::new(ElectrumContext {
            chainstate,
            mempool,
            mempool_policy,
            mempool_metrics,
            fee_estimator,
            mempool_flags: skip_script_flags,
            chain_params: params,
            tx_announce,
            block_announce,
            header_cp_cache: Arc::new(HeaderCheckpointCache::default()),
            touched_cache: Arc::new(TouchedScripthashCache::default()),
        });

        TestFixture {
            ctx,
            data_dir,
            address_a,
            script_a,
            scripthash_a,
            address_b,
            scripthash_b,
            coinbase_txid,
            spend_txid,
            block2_hash,
            coinbase_value,
        }
    }

    #[test]
    fn electrum_scripthash_matches_protocol_test_vectors() {
        // Satoshi genesis P2PKH scriptPubKey (1A1zP1eP5QGefi2DMPTfTL5SLmv7DivfNa).
        let genesis_p2pkh =
            decode_hex("76a91462e907b15cbf27d5425399ebf6f0fb50ebb88f1888ac").expect("decode p2pkh");
        assert_eq!(
            scripthash_hex_from_script_pubkey(&genesis_p2pkh),
            "8b01df4e368ea28f8dc0423bcf7a4923e3a12d307c875e47a0cfbf90b5c39161"
        );

        // Standard ElectrumX documentation P2PKH vector.
        let doc_p2pkh = decode_hex("76a91412ab8dc588ca9d5787dde7eb29569da63c3a238c88ac")
            .expect("decode doc p2pkh");
        assert_eq!(
            scripthash_hex_from_script_pubkey(&doc_p2pkh),
            "d71ed039e053a393120487d7526b4416c00f38cbaf43716de918b435c629112c"
        );

        // Standard P2SH scriptPubKey (OP_HASH160 <20 zero bytes> OP_EQUAL).
        let p2sh_zeros =
            decode_hex("a914000000000000000000000000000000000000000087").expect("decode p2sh");
        assert_eq!(
            scripthash_hex_from_script_pubkey(&p2sh_zeros),
            "b9901801e6435ab955aaa1951eb893427b547122992a2348b953ad414bc7ad7f"
        );

        // Round-trip from Electrum scripthash back to AddressIndex internal sha256 key.
        let sh = scripthash_from_script_pubkey(&genesis_p2pkh);
        assert_eq!(index_key_from_scripthash(&sh), sha256(&genesis_p2pkh));
    }

    #[test]
    fn merkle_branch_verifies_for_odd_and_even_tx_counts() {
        for count in [1usize, 2, 3, 4, 5, 7] {
            let leaves: Vec<Hash256> = (0..count).map(|i| sha256(&[i as u8])).collect();
            for pos in 0..count {
                let (branch, root) = compute_merkle_branch(&leaves, pos).expect("merkle branch");
                let mut cur = leaves[pos];
                let mut idx = pos;
                for sibling in &branch {
                    cur = if idx.is_multiple_of(2) {
                        sha256d_chunks(&[&cur, sibling])
                    } else {
                        sha256d_chunks(&[sibling, &cur])
                    };
                    idx /= 2;
                }
                assert_eq!(cur, root, "mismatch for count={count}, pos={pos}");
            }
        }
    }

    #[test]
    fn non_loopback_tor_warning_triggers_only_when_needed() {
        let loopback: SocketAddr = "127.0.0.1:50001".parse().unwrap();
        let any: SocketAddr = "0.0.0.0:50001".parse().unwrap();
        assert!(non_loopback_tor_warning("--electrum-addr", loopback, true).is_none());
        assert!(non_loopback_tor_warning("--electrum-addr", any, false).is_none());
        let warn = non_loopback_tor_warning("--electrum-addr", any, true)
            .expect("should warn for non-loopback in tor mode");
        assert!(warn.contains("0.0.0.0:50001"));
        assert!(warn.contains("--tor"));

        // Strict bind validation refuses non-loopback in Tor/proxy mode unless explicitly overridden.
        let loopback_v6: SocketAddr = "[::1]:50001".parse().unwrap();
        assert_eq!(
            validate_tor_service_bind("--electrum-addr", loopback, true, false).unwrap(),
            None
        );
        assert_eq!(
            validate_tor_service_bind("--electrum-addr", loopback_v6, true, false).unwrap(),
            None
        );
        assert_eq!(
            validate_tor_service_bind("--electrum-addr", any, false, false).unwrap(),
            None
        );
        let refused = validate_tor_service_bind("--dashboard-addr", any, true, false)
            .expect_err("non-loopback bind must be refused in Tor/proxy mode");
        assert!(refused.contains("--allow-non-loopback-in-tor"));
        let override_warn = validate_tor_service_bind("--dashboard-addr", any, true, true)
            .expect("explicit override must allow non-loopback bind")
            .expect("explicit override must emit warning");
        assert!(override_warn.contains("0.0.0.0:50001"));
    }

    fn seed_fee_estimator(fee_estimator: &Mutex<FeeEstimator>) {
        let mut estimator = fee_estimator.lock().unwrap();
        for height in 1u32..=20 {
            let entry = crate::fee_estimator::BlockTxInfo {
                fee: 2_000,
                size: 250,
                height: height.saturating_sub(1),
                priority: 0.0,
                was_clear_at_entry: true,
            };
            let entries = vec![entry; 50];
            estimator.process_block(height, &entries, true);
        }
    }

    async fn send_rpc_line(
        writer: &mut tokio::net::tcp::OwnedWriteHalf,
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
        payload: &str,
    ) -> Value {
        writer
            .write_all(format!("{payload}\n").as_bytes())
            .await
            .expect("write electrum line");
        writer.flush().await.expect("flush");
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .expect("read electrum line");
        serde_json::from_str(line.trim()).expect("parse electrum json response")
    }

    #[tokio::test]
    async fn electrum_tcp_server_end_to_end_protocol_1_4() {
        let fixture = build_regtest_fixture(ChainStateOptions::full());

        // Populate fee estimator with block observations so estimatefee succeeds.
        seed_fee_estimator(&fixture.ctx.fee_estimator);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_ctx = Arc::clone(&fixture.ctx);
        let server_handle = tokio::spawn(async move {
            serve_electrum_with_listener(listener, server_ctx, Duration::from_secs(30), shutdown_rx)
                .await
        });

        let stream = TcpStream::connect(addr).await.expect("connect");
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        // 1. server.version, server.features, server.ping, server.banner, server.donation_address
        let ver = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":1,"method":"server.version","params":["test-client","1.4"]}"#,
        )
        .await;
        assert_eq!(ver["result"], json!([ELECTRUM_SERVER_VERSION, "1.4"]));

        let ver_bad = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":101,"method":"server.version","params":["old-client","1.2"]}"#,
        )
        .await;
        assert!(ver_bad["error"].is_object());

        let features = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":2,"method":"server.features","params":[]}"#,
        )
        .await;
        assert_eq!(features["result"]["protocol_min"], "1.4");
        assert_eq!(features["result"]["protocol_max"], "1.4");
        assert_eq!(features["result"]["hash_function"], "sha256");
        assert!(features["result"]["pruning"].is_null());
        assert_eq!(
            features["result"]["genesis_hash"],
            hash256_to_hex(&fixture.ctx.chain_params.consensus.hash_genesis_block)
        );

        let ping = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":3,"method":"server.ping"}"#,
        )
        .await;
        assert!(ping["result"].is_null());

        let donation = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":4,"method":"server.donation_address"}"#,
        )
        .await;
        assert_eq!(donation["result"], "");

        // 2. blockchain.headers.subscribe & blockchain.block.header (with and without cp_height)
        let tip_sub = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":5,"method":"blockchain.headers.subscribe"}"#,
        )
        .await;
        assert_eq!(tip_sub["result"]["height"], 102);
        let tip_header_hex = tip_sub["result"]["hex"].as_str().expect("header hex");
        assert!(!tip_header_hex.is_empty());

        let hdr_raw = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":6,"method":"blockchain.block.header","params":[102]}"#,
        )
        .await;
        assert_eq!(hdr_raw["result"], tip_header_hex);

        let hdr_cp = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":7,"method":"blockchain.block.header","params":[1, 102]}"#,
        )
        .await;
        assert!(hdr_cp["result"]["header"].is_string());
        let cp_branch: Vec<Hash256> = hdr_cp["result"]["branch"]
            .as_array()
            .expect("branch array")
            .iter()
            .map(|v| parse_strict_hash256(v.as_str().unwrap()).unwrap())
            .collect();
        let cp_root = parse_strict_hash256(hdr_cp["result"]["root"].as_str().unwrap()).unwrap();
        let mut hdr_cur = fixture.ctx.chainstate.height_hash(1).unwrap().unwrap();
        let mut hdr_idx = 1usize;
        for sib in &cp_branch {
            hdr_cur = if hdr_idx.is_multiple_of(2) {
                sha256d_chunks(&[&hdr_cur, sib])
            } else {
                sha256d_chunks(&[sib, &hdr_cur])
            };
            hdr_idx /= 2;
        }
        assert_eq!(hdr_cur, cp_root);

        let hdr_bad_cp = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":8,"method":"blockchain.block.header","params":[102, 50]}"#,
        )
        .await;
        assert!(hdr_bad_cp["error"].is_object());

        let hdrs_batch = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":9,"method":"blockchain.block.headers","params":[100, 5000]}"#,
        )
        .await;
        assert_eq!(hdrs_batch["result"]["count"], 3);
        assert_eq!(hdrs_batch["result"]["max"], 2016);

        // 3. Scripthash balance / listunspent / get_history / subscribe
        let bal_b = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":10,"method":"blockchain.scripthash.get_balance","params":["{}"]}}"#,
                fixture.scripthash_b
            ),
        )
        .await;
        assert_eq!(bal_b["result"]["confirmed"], 100_000);
        assert_eq!(bal_b["result"]["unconfirmed"], 0);

        let utxos_b = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":11,"method":"blockchain.scripthash.listunspent","params":["{}"]}}"#,
                fixture.scripthash_b
            ),
        )
        .await;
        let utxo_arr = utxos_b["result"].as_array().expect("utxos array");
        assert_eq!(utxo_arr.len(), 1);
        assert_eq!(utxo_arr[0]["tx_hash"], hash256_to_hex(&fixture.spend_txid));
        assert_eq!(utxo_arr[0]["tx_pos"], 0);
        assert_eq!(utxo_arr[0]["height"], 102);
        assert_eq!(utxo_arr[0]["value"], 100_000);

        let hist_a = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":12,"method":"blockchain.scripthash.get_history","params":["{}"]}}"#,
                fixture.scripthash_a
            ),
        )
        .await;
        let hist_arr = hist_a["result"].as_array().expect("history array");
        assert_eq!(hist_arr.len(), 2);
        assert_eq!(hist_arr[0]["height"], 1);
        assert_eq!(
            hist_arr[0]["tx_hash"],
            hash256_to_hex(&fixture.coinbase_txid)
        );
        assert_eq!(hist_arr[1]["height"], 102);
        assert_eq!(hist_arr[1]["tx_hash"], hash256_to_hex(&fixture.spend_txid));

        // Unused scripthash subscribe returns null.
        let unused_sh = "00".repeat(32);
        let sub_unused = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":13,"method":"blockchain.scripthash.subscribe","params":["{unused_sh}"]}}"#
            ),
        )
        .await;
        assert!(sub_unused["result"].is_null());

        // Active scripthash subscribe returns deterministic 64-char sha256 status.
        let sub_b = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":14,"method":"blockchain.scripthash.subscribe","params":["{}"]}}"#,
                fixture.scripthash_b
            ),
        )
        .await;
        let expected_status_b = encode_hex(&sha256(
            format!("{}:102:", hash256_to_hex(&fixture.spend_txid)).as_bytes(),
        ));
        assert_eq!(sub_b["result"], expected_status_b);

        // 4. blockchain.transaction.get (raw + verbose) & get_merkle
        let tx_raw = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":15,"method":"blockchain.transaction.get","params":["{}", false]}}"#,
                hash256_to_hex(&fixture.spend_txid)
            ),
        )
        .await;
        assert!(tx_raw["result"].as_str().is_some_and(|s| !s.is_empty()));

        let tx_verbose = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":16,"method":"blockchain.transaction.get","params":["{}", true]}}"#,
                hash256_to_hex(&fixture.spend_txid)
            ),
        )
        .await;
        assert_eq!(
            tx_verbose["result"]["txid"],
            hash256_to_hex(&fixture.spend_txid)
        );
        assert_eq!(tx_verbose["result"]["height"], 102);
        assert_eq!(tx_verbose["result"]["confirmations"], 1);
        assert_eq!(
            tx_verbose["result"]["blockhash"],
            hash256_to_hex(&fixture.block2_hash)
        );

        let merkle = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":17,"method":"blockchain.transaction.get_merkle","params":["{}", 102]}}"#,
                hash256_to_hex(&fixture.spend_txid)
            ),
        )
        .await;
        assert_eq!(merkle["result"]["block_height"], 102);
        assert_eq!(merkle["result"]["pos"], 1);
        let tx_branch = merkle["result"]["merkle"].as_array().unwrap();
        assert_eq!(tx_branch.len(), 1);
        let sibling = parse_strict_hash256(tx_branch[0].as_str().unwrap()).unwrap();
        let expected_root = BlockHeader::consensus_decode(
            &fixture
                .ctx
                .chainstate
                .block_header_bytes(&fixture.block2_hash)
                .unwrap()
                .unwrap(),
        )
        .unwrap()
        .merkle_root;
        assert_eq!(
            sha256d_chunks(&[&sibling, &fixture.spend_txid]),
            expected_root
        );

        // 5. Broadcast a valid mempool transaction spending script_b's UTXO -> script_a,
        //    then verify unconfirmed balance, listunspent, history, mempool.get_fee_histogram, and push notification!
        let mut tx_announce_rx = fixture.ctx.tx_announce.subscribe();
        let mempool_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: fixture.spend_txid,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 95_000,
                script_pubkey: fixture.script_a.clone(),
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
        let mempool_txid = mempool_tx.txid().unwrap();
        let mempool_raw_hex = encode_hex(&mempool_tx.consensus_encode().unwrap());

        let broadcast_resp = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":18,"method":"blockchain.transaction.broadcast","params":["{mempool_raw_hex}"]}}"#
            ),
        )
        .await;
        // Response or push notification may arrive in either order after broadcast; collect until id=18.
        let mut got_broadcast = false;
        let mut got_push_notif = false;
        let mut first = broadcast_resp;
        for _ in 0..3 {
            if first.get("id") == Some(&json!(18)) {
                assert_eq!(first["result"], hash256_to_hex(&mempool_txid));
                got_broadcast = true;
            } else if first.get("method") == Some(&json!("blockchain.scripthash.subscribe")) {
                assert_eq!(first["params"][0], fixture.scripthash_b);
                assert!(first["params"][1].is_string());
                got_push_notif = true;
            }
            if got_broadcast && got_push_notif {
                break;
            }
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .expect("read next frame")
                .expect("io ok");
            first = serde_json::from_str(line.trim()).expect("parse next frame");
        }
        assert!(got_broadcast, "expected broadcast response");
        assert!(got_push_notif, "expected live scripthash push notification");
        assert_eq!(tx_announce_rx.try_recv().ok(), Some(mempool_txid));

        // Verify negative unconfirmed balance on script_b and positive unconfirmed balance on script_a.
        let bal_b_after = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":19,"method":"blockchain.scripthash.get_balance","params":["{}"]}}"#,
                fixture.scripthash_b
            ),
        )
        .await;
        assert_eq!(bal_b_after["result"]["confirmed"], 100_000);
        assert_eq!(bal_b_after["result"]["unconfirmed"], -100_000);

        let utxos_b_after = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":20,"method":"blockchain.scripthash.listunspent","params":["{}"]}}"#,
                fixture.scripthash_b
            ),
        )
        .await;
        assert!(utxos_b_after["result"].as_array().unwrap().is_empty());

        let bal_a_after = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":21,"method":"blockchain.scripthash.get_balance","params":["{}"]}}"#,
                fixture.scripthash_a
            ),
        )
        .await;
        assert_eq!(
            bal_a_after["result"]["confirmed"],
            fixture.coinbase_value - 101_000
        );
        assert_eq!(bal_a_after["result"]["unconfirmed"], 95_000);

        // 6. mempool.get_fee_histogram, blockchain.estimatefee, blockchain.relayfee
        let histo = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":22,"method":"mempool.get_fee_histogram"}"#,
        )
        .await;
        let bins = histo["result"].as_array().expect("histogram array");
        assert_eq!(bins.len(), 1);
        assert!(bins[0][0].as_f64().unwrap() > 0.0);
        assert!(bins[0][1].as_u64().unwrap() > 0);

        let est = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":23,"method":"blockchain.estimatefee","params":[2]}"#,
        )
        .await;
        assert!(est["result"].as_f64().unwrap() > 0.0);

        let relay = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":24,"method":"blockchain.relayfee"}"#,
        )
        .await;
        assert!((relay["result"].as_f64().unwrap() - 0.000001).abs() < 1e-12);

        // Unsubscribe returns true first time, false second time.
        let unsub1 = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":241,"method":"blockchain.scripthash.unsubscribe","params":["{}"]}}"#,
                fixture.scripthash_b
            ),
        )
        .await;
        assert_eq!(unsub1["result"], true);
        let unsub2 = send_rpc_line(
            &mut write_half,
            &mut reader,
            &format!(
                r#"{{"jsonrpc":"2.0","id":242,"method":"blockchain.scripthash.unsubscribe","params":["{}"]}}"#,
                fixture.scripthash_b
            ),
        )
        .await;
        assert_eq!(unsub2["result"], false);

        // 7. JSON-RPC batch request, malformed JSON, oversized batch, and oversized line rejection.
        let batch = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"[{"jsonrpc":"2.0","id":"b1","method":"server.ping"},{"jsonrpc":"2.0","id":"b2","method":"server.donation_address"}]"#,
        )
        .await;
        let batch_arr = batch.as_array().expect("batch array");
        assert_eq!(batch_arr.len(), 2);
        assert_eq!(batch_arr[0]["id"], "b1");
        assert!(batch_arr[0]["result"].is_null());
        assert_eq!(batch_arr[1]["id"], "b2");
        assert_eq!(batch_arr[1]["result"], "");

        let parse_err = send_rpc_line(&mut write_half, &mut reader, "{not-valid-json").await;
        assert_eq!(parse_err["error"]["code"], JSONRPC_PARSE_ERROR);

        let unknown_method = send_rpc_line(
            &mut write_half,
            &mut reader,
            r#"{"jsonrpc":"2.0","id":25,"method":"blockchain.does_not_exist"}"#,
        )
        .await;
        assert_eq!(unknown_method["error"]["code"], JSONRPC_METHOD_NOT_FOUND);

        // Batch > 64 rejected cleanly.
        let big_batch = format!(
            "[{}]",
            vec![r#"{"jsonrpc":"2.0","id":1,"method":"server.ping"}"#; 65].join(",")
        );
        let big_batch_resp = send_rpc_line(&mut write_half, &mut reader, &big_batch).await;
        assert_eq!(big_batch_resp["error"]["code"], JSONRPC_INVALID_REQUEST);

        // Oversized line (> 256 KiB) rejected cleanly and closes connection.
        let oversized = "a".repeat(MAX_ELECTRUM_LINE_BYTES + 128);
        let oversized_resp = send_rpc_line(&mut write_half, &mut reader, &oversized).await;
        assert_eq!(oversized_resp["error"]["code"], JSONRPC_INVALID_REQUEST);

        let _ = shutdown_tx.send(true);
        server_handle.await.expect("join").expect("clean shutdown");
    }

    #[test]
    fn electrum_and_esplora_report_disabled_indexes_cleanly() {
        assert_index_services_unavailable(build_regtest_fixture(ChainStateOptions::standard()));
    }

    #[test]
    fn index_readiness_electrum_and_esplora_reject_populated_incomplete_indexes() {
        let fixture = build_regtest_fixture(ChainStateOptions::full());
        let chain = &fixture.ctx.chainstate;
        fluxd_chainstate::index_readiness::IndexCoverage::invalidate(
            chain.store(),
            &chain.best_block().unwrap().unwrap(),
            &[SecondaryIndex::Tx, SecondaryIndex::Address],
        )
        .unwrap();
        assert_index_services_unavailable(fixture);
    }

    fn assert_index_services_unavailable(fixture: TestFixture) {
        let sh_err = execute_electrum_method(
            fixture.ctx.as_ref(),
            "blockchain.scripthash.get_balance",
            &[Value::String(fixture.scripthash_a.clone())],
        )
        .unwrap_err();
        assert_eq!(sh_err.0, ELECTRUM_SERVER_ERROR);
        assert!(sh_err.1.contains("addressindex"));

        let tx_err = execute_electrum_method(
            fixture.ctx.as_ref(),
            "blockchain.transaction.get",
            &[Value::String(hash256_to_hex(&fixture.spend_txid))],
        )
        .unwrap_err();
        assert_eq!(tx_err.0, ELECTRUM_SERVER_ERROR);
        assert!(tx_err.1.contains("txindex"));

        let esplora_addr = handle_esplora_route(
            "GET",
            &format!("/address/{}", fixture.address_a),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(esplora_addr.status, "503 Service Unavailable");

        let esplora_tx = handle_esplora_route(
            "GET",
            &format!("/tx/{}", hash256_to_hex(&fixture.spend_txid)),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(esplora_tx.status, "503 Service Unavailable");
    }

    #[test]
    fn esplora_rest_handlers_cover_all_endpoints_and_errors() {
        let fixture = build_regtest_fixture(ChainStateOptions::full());

        // Seed fee estimator so /fee-estimates has entries.
        seed_fee_estimator(&fixture.ctx.fee_estimator);

        // Tip height & hash
        let tip_height =
            handle_esplora_route("GET", "/blocks/tip/height", &[], fixture.ctx.as_ref());
        assert_eq!(tip_height.status, "200 OK");
        assert_eq!(tip_height.body, "102");

        let tip_hash = handle_esplora_route("GET", "/blocks/tip/hash", &[], fixture.ctx.as_ref());
        assert_eq!(tip_hash.status, "200 OK");
        assert_eq!(tip_hash.body, hash256_to_hex(&fixture.block2_hash));

        // Block by height and block metadata by hash
        let height_hash =
            handle_esplora_route("GET", "/block-height/102", &[], fixture.ctx.as_ref());
        assert_eq!(height_hash.status, "200 OK");
        assert_eq!(height_hash.body, tip_hash.body);

        let block_resp = handle_esplora_route(
            "GET",
            &format!("/block/{}", tip_hash.body),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(block_resp.status, "200 OK");
        let block_json: Value = serde_json::from_str(&block_resp.body).expect("block json");
        assert_eq!(block_json["id"], tip_hash.body);
        assert_eq!(block_json["height"], 102);
        assert_eq!(block_json["tx_count"], 2);
        assert!(block_json["size"].as_u64().unwrap() > 0);
        assert!(block_json["mediantime"].as_u64().unwrap() > 0);

        // Tx JSON, hex, and status
        let spend_hex_id = hash256_to_hex(&fixture.spend_txid);
        let tx_resp = handle_esplora_route(
            "GET",
            &format!("/tx/{spend_hex_id}"),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(tx_resp.status, "200 OK");
        let tx_json: Value = serde_json::from_str(&tx_resp.body).expect("tx json");
        assert_eq!(tx_json["txid"], spend_hex_id);
        assert_eq!(tx_json["fee"], 1_000);
        assert_eq!(tx_json["status"]["confirmed"], true);
        assert_eq!(tx_json["status"]["block_height"], 102);
        assert_eq!(
            tx_json["vin"][0]["prevout"]["value"],
            fixture.coinbase_value
        );

        let tx_hex_resp = handle_esplora_route(
            "GET",
            &format!("/tx/{spend_hex_id}/hex"),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(tx_hex_resp.status, "200 OK");
        assert!(decode_hex(&tx_hex_resp.body).is_some());

        let tx_status_resp = handle_esplora_route(
            "GET",
            &format!("/tx/{spend_hex_id}/status"),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(tx_status_resp.status, "200 OK");
        let status_json: Value = serde_json::from_str(&tx_status_resp.body).expect("status json");
        assert_eq!(status_json["confirmed"], true);
        assert_eq!(status_json["block_height"], 102);

        // Address summary, UTXOs, txs, and scripthash equivalents
        let addr_resp = handle_esplora_route(
            "GET",
            &format!("/address/{}", fixture.address_b),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(addr_resp.status, "200 OK");
        let addr_json: Value = serde_json::from_str(&addr_resp.body).expect("addr json");
        assert_eq!(addr_json["address"], fixture.address_b);
        assert_eq!(addr_json["chain_stats"]["funded_txo_count"], 1);
        assert_eq!(addr_json["chain_stats"]["funded_txo_sum"], 100_000);
        assert_eq!(addr_json["chain_stats"]["tx_count"], 1);

        let utxo_resp = handle_esplora_route(
            "GET",
            &format!("/address/{}/utxo", fixture.address_b),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(utxo_resp.status, "200 OK");
        let utxos: Value = serde_json::from_str(&utxo_resp.body).expect("utxo json");
        assert_eq!(utxos.as_array().unwrap().len(), 1);
        assert_eq!(utxos[0]["txid"], spend_hex_id);
        assert_eq!(utxos[0]["vout"], 0);
        assert_eq!(utxos[0]["value"], 100_000);
        assert_eq!(utxos[0]["status"]["confirmed"], true);

        let sh_resp = handle_esplora_route(
            "GET",
            &format!("/scripthash/{}", fixture.scripthash_b),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(sh_resp.status, "200 OK");
        let sh_json: Value = serde_json::from_str(&sh_resp.body).expect("sh json");
        assert_eq!(sh_json["scripthash"], fixture.scripthash_b);
        assert_eq!(sh_json["chain_stats"]["funded_txo_sum"], 100_000);

        let sh_utxo = handle_esplora_route(
            "GET",
            &format!("/scripthash/{}/utxo", fixture.scripthash_b),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(sh_utxo.status, "200 OK");
        assert_eq!(sh_utxo.body, utxo_resp.body);

        let addr_txs = handle_esplora_route(
            "GET",
            &format!("/address/{}/txs", fixture.address_a),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(addr_txs.status, "200 OK");
        let txs_arr: Value = serde_json::from_str(&addr_txs.body).expect("txs json");
        assert_eq!(txs_arr.as_array().unwrap().len(), 2);
        // Most recent block first.
        assert_eq!(txs_arr[0]["txid"], spend_hex_id);
        assert_eq!(txs_arr[1]["txid"], hash256_to_hex(&fixture.coinbase_txid));

        // POST /tx broadcast & /mempool
        let mp_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: fixture.spend_txid,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 96_000,
                script_pubkey: fixture.script_a.clone(),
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
        let mp_txid = mp_tx.txid().unwrap();
        let mp_hex = encode_hex(&mp_tx.consensus_encode().unwrap());
        let post_resp =
            handle_esplora_route("POST", "/tx", mp_hex.as_bytes(), fixture.ctx.as_ref());
        assert_eq!(post_resp.status, "200 OK");
        assert_eq!(post_resp.body, hash256_to_hex(&mp_txid));

        let mp_resp = handle_esplora_route("GET", "/mempool", &[], fixture.ctx.as_ref());
        assert_eq!(mp_resp.status, "200 OK");
        let mp_json: Value = serde_json::from_str(&mp_resp.body).expect("mempool json");
        assert_eq!(mp_json["count"], 1);
        assert_eq!(mp_json["total_fee"], 4_000);
        assert_eq!(mp_json["fee_histogram"].as_array().unwrap().len(), 1);

        let fee_resp = handle_esplora_route("GET", "/fee-estimates", &[], fixture.ctx.as_ref());
        assert_eq!(fee_resp.status, "200 OK");
        let fee_json: Value = serde_json::from_str(&fee_resp.body).expect("fee json");
        assert!(fee_json
            .as_object()
            .unwrap()
            .values()
            .any(|v| v.as_f64().unwrap_or(0.0) > 0.0));

        // Invalid input 400 / 404 handling
        assert_eq!(
            handle_esplora_route("GET", "/block/not-a-hash", &[], fixture.ctx.as_ref()).status,
            "400 Bad Request"
        );
        assert_eq!(
            handle_esplora_route(
                "GET",
                &format!("/block/{}", "00".repeat(32)),
                &[],
                fixture.ctx.as_ref(),
            )
            .status,
            "404 Not Found"
        );
        assert_eq!(
            handle_esplora_route("GET", "/block-height/999999", &[], fixture.ctx.as_ref()).status,
            "404 Not Found"
        );
        assert_eq!(
            handle_esplora_route("GET", "/block-height/-5", &[], fixture.ctx.as_ref()).status,
            "400 Bad Request"
        );
        assert_eq!(
            handle_esplora_route("GET", "/tx/deadbeef", &[], fixture.ctx.as_ref()).status,
            "400 Bad Request"
        );
        assert_eq!(
            handle_esplora_route(
                "GET",
                &format!("/tx/{}", "11".repeat(32)),
                &[],
                fixture.ctx.as_ref(),
            )
            .status,
            "404 Not Found"
        );
        assert_eq!(
            handle_esplora_route("GET", "/address/notanaddress", &[], fixture.ctx.as_ref()).status,
            "400 Bad Request"
        );
        assert_eq!(
            handle_esplora_route("GET", "/scripthash/short", &[], fixture.ctx.as_ref()).status,
            "400 Bad Request"
        );
        assert_eq!(
            handle_esplora_route("POST", "/tx", b"not-valid-hex", fixture.ctx.as_ref()).status,
            "400 Bad Request"
        );
        assert_eq!(
            handle_esplora_route("GET", "/unknown/path", &[], fixture.ctx.as_ref()).status,
            "404 Not Found"
        );
    }

    #[tokio::test]
    async fn standalone_esplora_server_enforces_host_and_body_bounds() {
        let fixture = build_regtest_fixture(ChainStateOptions::full());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_ctx = Arc::clone(&fixture.ctx);
        let handle = tokio::spawn(async move {
            serve_esplora_with_listener(listener, server_ctx, shutdown_rx).await
        });

        let mut stream = TcpStream::connect(addr)
            .await
            .expect("connect standalone esplora");

        // GET /blocks/tip/height succeeds with valid loopback Host header.
        let req =
            format!("GET /blocks/tip/height HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(resp.ends_with("\r\n\r\n102"));

        // Oversized POST /tx returns 413 Payload Too Large.
        let mut stream2 = TcpStream::connect(addr).await.expect("connect 2");
        let oversized_len = MAX_ESPLORA_TX_BODY_BYTES + 1;
        let req2 =
            format!("POST /tx HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {oversized_len}\r\n\r\n");
        stream2.write_all(req2.as_bytes()).await.unwrap();
        let mut resp2 = String::new();
        stream2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 413 Payload Too Large\r\n"));

        let _ = shutdown_tx.send(true);
        handle.await.expect("join").expect("clean shutdown");
    }

    #[test]
    fn electrum_and_esplora_enforce_scripthash_utxo_and_history_caps() {
        use fluxd_chainstate::address_index::address_outpoint_key_with_script_hash;
        use fluxd_storage::Column;

        let fixture = build_regtest_fixture(ChainStateOptions::full());

        // 1. Seed MAX_SCRIPTHASH_UTXOS + 1 outpoints for a synthetic script -> must fail bounded.
        let utxo_script = p2pkh_script([0xaa; 20]);
        let utxo_sh = scripthash_from_script_pubkey(&utxo_script);
        let utxo_sh_hex = encode_hex(&utxo_sh);
        let utxo_index_key = index_key_from_scripthash(&utxo_sh);
        let mut utxo_batch = WriteBatch::new();
        for i in 0..=(MAX_SCRIPTHASH_UTXOS as u32) {
            let mut txid = [0u8; 32];
            txid[..4].copy_from_slice(&i.to_le_bytes());
            let op = OutPoint {
                hash: txid,
                index: 0,
            };
            let key = address_outpoint_key_with_script_hash(&utxo_index_key, &op);
            utxo_batch.put(Column::AddressOutpoint, key, []);
        }
        fixture
            .ctx
            .chainstate
            .commit_batch(utxo_batch)
            .expect("commit oversized utxo index");

        let unspent_err = execute_electrum_method(
            fixture.ctx.as_ref(),
            "blockchain.scripthash.listunspent",
            &[Value::String(utxo_sh_hex.clone())],
        )
        .expect_err("listunspent must enforce MAX_SCRIPTHASH_UTXOS");
        assert_eq!(unspent_err.0, ELECTRUM_SERVER_ERROR);
        assert!(unspent_err.1.contains(&MAX_SCRIPTHASH_UTXOS.to_string()));

        let bal_err = execute_electrum_method(
            fixture.ctx.as_ref(),
            "blockchain.scripthash.get_balance",
            &[Value::String(utxo_sh_hex.clone())],
        )
        .expect_err("get_balance must enforce MAX_SCRIPTHASH_UTXOS");
        assert_eq!(bal_err.0, ELECTRUM_SERVER_ERROR);

        let esplora_utxo_err = handle_esplora_route(
            "GET",
            &format!("/scripthash/{utxo_sh_hex}/utxo"),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(esplora_utxo_err.status, "413 Payload Too Large");

        // 2. Seed MAX_SCRIPTHASH_HISTORY_ITEMS + 1 distinct confirmed txs in AddressDelta.
        let hist_script = p2pkh_script([0xbb; 20]);
        let hist_sh = scripthash_from_script_pubkey(&hist_script);
        let hist_sh_hex = encode_hex(&hist_sh);
        let hist_index_key = index_key_from_scripthash(&hist_sh);
        let mut hist_batch = WriteBatch::new();
        for i in 0..=(MAX_SCRIPTHASH_HISTORY_ITEMS as u32) {
            let mut key = [0u8; 77];
            key[..32].copy_from_slice(&hist_index_key);
            key[32..36].copy_from_slice(&1u32.to_be_bytes());
            key[36..40].copy_from_slice(&i.to_be_bytes());
            key[40..44].copy_from_slice(&i.to_le_bytes());
            key[72..76].copy_from_slice(&0u32.to_le_bytes());
            key[76] = 0;
            hist_batch.put(Column::AddressDelta, key, 1_000i64.to_le_bytes());
        }
        fixture
            .ctx
            .chainstate
            .commit_batch(hist_batch)
            .expect("commit oversized history index");

        let hist_err = execute_electrum_method(
            fixture.ctx.as_ref(),
            "blockchain.scripthash.get_history",
            &[Value::String(hist_sh_hex.clone())],
        )
        .expect_err("get_history must enforce MAX_SCRIPTHASH_HISTORY_ITEMS");
        assert_eq!(hist_err.0, ELECTRUM_SERVER_ERROR);
        assert!(hist_err
            .1
            .contains(&MAX_SCRIPTHASH_HISTORY_ITEMS.to_string()));

        let sub_err = execute_electrum_method(
            fixture.ctx.as_ref(),
            "blockchain.scripthash.subscribe",
            &[Value::String(hist_sh_hex.clone())],
        )
        .expect_err("subscribe must enforce MAX_SCRIPTHASH_HISTORY_ITEMS");
        assert_eq!(sub_err.0, ELECTRUM_SERVER_ERROR);

        let esplora_stats_err = handle_esplora_route(
            "GET",
            &format!("/scripthash/{hist_sh_hex}"),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(esplora_stats_err.status, "413 Payload Too Large");

        let esplora_txs_err = handle_esplora_route(
            "GET",
            &format!("/scripthash/{hist_sh_hex}/txs"),
            &[],
            fixture.ctx.as_ref(),
        );
        assert_eq!(esplora_txs_err.status, "413 Payload Too Large");
    }

    #[tokio::test]
    async fn electrum_per_ip_conn_cap_and_request_cost_budget_enforced() {
        // Verify IPv4-mapped IPv6 canonicalization.
        let v4: IpAddr = "127.0.0.1".parse().unwrap();
        let v4_mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(canonical_ip(v4_mapped), v4);
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        assert_eq!(canonical_ip(v6), v6);

        let fixture = build_regtest_fixture(ChainStateOptions::full());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_ctx = Arc::clone(&fixture.ctx);
        let handle = tokio::spawn(async move {
            serve_electrum_with_options(
                listener,
                server_ctx,
                Duration::from_secs(30),
                Duration::from_millis(50),
                MAX_ELECTRUM_CONNS_PER_IP,
                shutdown_rx,
            )
            .await
        });

        // Open MAX_ELECTRUM_CONNS_PER_IP (8) active connections and verify each is live.
        let mut active = Vec::with_capacity(MAX_ELECTRUM_CONNS_PER_IP);
        for idx in 0..MAX_ELECTRUM_CONNS_PER_IP {
            let stream = TcpStream::connect(addr).await.expect("connect");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let resp = send_rpc_line(
                &mut write_half,
                &mut reader,
                &format!(r#"{{"jsonrpc":"2.0","id":{idx},"method":"server.ping"}}"#),
            )
            .await;
            assert!(resp["result"].is_null());
            active.push((reader, write_half));
        }

        // 9th concurrent connection from the same IP must be refused/closed cleanly.
        let extra = TcpStream::connect(addr).await.expect("tcp dial 9th");
        let (extra_r, mut extra_w) = extra.into_split();
        let mut extra_reader = BufReader::new(extra_r);
        let _ = extra_w
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"server.ping\"}\n")
            .await;
        let mut extra_line = String::new();
        let read_res = tokio::time::timeout(
            Duration::from_secs(2),
            extra_reader.read_line(&mut extra_line),
        )
        .await
        .expect("9th conn should close promptly");
        match read_res {
            Ok(0) | Err(_) => {}
            Ok(_) => panic!(
                "expected 9th connection over per-IP limit to be rejected, got: {extra_line}"
            ),
        }

        // Dropping one active connection frees a per-IP slot.
        let (mut reader0, mut writer0) = active.remove(0);
        drop(active);

        // Bursting expensive calls exceeding ELECTRUM_CONN_COST_BUCKET_MAX (200) triggers rate limit.
        let expensive_batch: Vec<String> = (0..50)
            .map(|i| {
                format!(
                    r#"{{"jsonrpc":"2.0","id":{i},"method":"blockchain.scripthash.get_history","params":["{}"]}}"#,
                    fixture.scripthash_a
                )
            })
            .collect();
        let batch_line = format!("[{}]", expensive_batch.join(","));
        let batch_resp = send_rpc_line(&mut writer0, &mut reader0, &batch_line).await;
        let arr = batch_resp.as_array().expect("batch array");
        assert_eq!(arr.len(), 50);
        assert!(arr[0].get("result").is_some(), "early items must succeed");
        let rate_limited_count = arr
            .iter()
            .filter(|item| {
                item.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .is_some_and(|msg| msg.contains("rate limit"))
            })
            .count();
        assert!(
            rate_limited_count >= 5,
            "expected tail of 50x5=250 cost batch to hit 200-unit budget, got {rate_limited_count} rate-limited"
        );

        let _ = shutdown_tx.send(true);
        handle.await.expect("join").expect("clean shutdown");
    }

    #[test]
    fn electrum_subscriptions_are_targeted_to_touched_scripthashes_only() {
        let fixture = build_regtest_fixture(ChainStateOptions::full());

        // Build a subscription set containing script_a, script_b, and 50 unrelated scripthashes.
        let sh_a = parse_electrum_scripthash(&fixture.scripthash_a).unwrap();
        let sh_b = parse_electrum_scripthash(&fixture.scripthash_b).unwrap();
        let tip = fixture.ctx.chainstate.best_block().unwrap().unwrap();
        let mut subs: HashMap<[u8; 32], (String, Option<String>, bool)> = HashMap::new();
        subs.insert(sh_a, (fixture.scripthash_a.clone(), None, false));
        subs.insert(sh_b, (fixture.scripthash_b.clone(), None, false));
        for idx in 1u8..=50 {
            let unrelated_script = p2pkh_script([idx.wrapping_add(0x40); 20]);
            let sh = scripthash_from_script_pubkey(&unrelated_script);
            subs.insert(sh, (encode_hex(&sh), None, false));
        }

        // Insert a mempool tx spending script_b's confirmed UTXO and paying script_a.
        let mp_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: fixture.spend_txid,
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 95_000,
                script_pubkey: fixture.script_a.clone(),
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
        let mp_hex = encode_hex(&mp_tx.consensus_encode().unwrap());
        let mp_txid = broadcast_raw_tx_hex(fixture.ctx.as_ref(), &mp_hex).expect("broadcast");

        let (affected, _) = select_affected_subscriptions(
            fixture.ctx.as_ref(),
            &subs,
            Some((tip.height, tip.hash)),
            &[],
            &[mp_txid],
            false,
        );
        let affected_set: HashSet<[u8; 32]> = affected.into_iter().collect();
        assert_eq!(affected_set.len(), 2);
        assert!(affected_set.contains(&sh_a));
        assert!(affected_set.contains(&sh_b));

        // An unrelated mempool tx touching none of the 52 subscriptions selects 0 candidates.
        let unrelated_out = p2pkh_script([0xee; 20]);
        let unrelated_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0xdd; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 10_000,
                script_pubkey: unrelated_out,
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
        let unrelated_txid = unrelated_tx.txid().unwrap();
        let unrelated_raw = unrelated_tx.consensus_encode().unwrap();
        let unrelated_len = unrelated_raw.len();
        fixture
            .ctx
            .mempool
            .lock()
            .unwrap()
            .insert(crate::mempool::MempoolEntry {
                txid: unrelated_txid,
                tx: unrelated_tx,
                raw: unrelated_raw,
                time: 1_700_000_050,
                height: 102,
                fee: 1_000,
                value_in: 11_000,
                modified_size: unrelated_len,
                priority: 0.0,
                was_clear_at_entry: true,
                fee_delta: 0,
                priority_delta: 0.0,
                spent_outpoints: vec![OutPoint {
                    hash: [0xdd; 32],
                    index: 0,
                }],
                parents: Vec::new(),
                sigops: 1,
            })
            .expect("insert unrelated tx");
        let (none_affected, _) = select_affected_subscriptions(
            fixture.ctx.as_ref(),
            &subs,
            Some((tip.height, tip.hash)),
            &[],
            &[unrelated_txid],
            false,
        );
        assert!(none_affected.is_empty());
    }

    #[test]
    fn header_checkpoint_proof_cache_hits_matches_direct_and_invalidates_on_tip_change() {
        let fixture = build_regtest_fixture(ChainStateOptions::full());

        // 1. First proof for cp_height=100 misses cache; second proof for a different target
        //    height with the same cp_height hits cache and matches direct merkle calculation.
        let tip = fixture.ctx.chainstate.best_block().unwrap().unwrap();
        let (branch1, root1) =
            build_header_checkpoint_proof(fixture.ctx.as_ref(), 10, 100, tip.height, tip.hash)
                .expect("cp proof 1");
        assert!(!branch1.is_empty());
        assert_eq!(fixture.ctx.header_cp_cache.stats(), (0, 1, 1));

        let (branch2, root2) =
            build_header_checkpoint_proof(fixture.ctx.as_ref(), 42, 100, tip.height, tip.hash)
                .expect("cp proof 2");
        assert_eq!(fixture.ctx.header_cp_cache.stats(), (1, 1, 1));
        assert_eq!(root1, root2);

        // Verify bit-for-bit equality with uncached compute_merkle_branch (including odd cp_height=99).
        let hashes_100: Vec<Hash256> = (0..=100)
            .map(|h| fixture.ctx.chainstate.height_hash(h).unwrap().unwrap())
            .collect();
        let (direct_branch, direct_root) = compute_merkle_branch(&hashes_100, 42).unwrap();
        assert_eq!(root2, hash256_to_hex(&direct_root));
        assert_eq!(
            branch2,
            direct_branch.iter().map(hash256_to_hex).collect::<Vec<_>>()
        );

        let (branch_odd, root_odd) =
            build_header_checkpoint_proof(fixture.ctx.as_ref(), 99, 99, tip.height, tip.hash)
                .expect("odd cp proof");
        let (direct_odd_branch, direct_odd_root) =
            compute_merkle_branch(&hashes_100[..=99], 99).unwrap();
        assert_eq!(root_odd, hash256_to_hex(&direct_odd_root));
        assert_eq!(
            branch_odd,
            direct_odd_branch
                .iter()
                .map(hash256_to_hex)
                .collect::<Vec<_>>()
        );
        assert_eq!(fixture.ctx.header_cp_cache.stats(), (1, 2, 2));

        // 2. Connecting a new block advances tip_hash and invalidates prior (cp_height, tip_hash) key.
        let tip_entry = fixture
            .ctx
            .chainstate
            .header_entry(&tip.hash)
            .unwrap()
            .unwrap();
        let next_height = tip.height + 1;
        let next_time = tip_entry
            .time
            .saturating_add(fixture.ctx.chain_params.consensus.pow_target_spacing.max(1) as u32);
        let next_bits = fixture
            .ctx
            .chainstate
            .next_work_required_bits(
                &tip.hash,
                next_height,
                next_time as i64,
                &fixture.ctx.chain_params.consensus,
            )
            .unwrap();
        let cb = build_regtest_coinbase(
            next_height,
            p2pkh_script([0x77; 20]),
            0,
            fixture.ctx.chain_params.as_ref(),
        );
        let cb_txid = cb.txid().unwrap();
        let next_header = BlockHeader {
            version: CURRENT_VERSION,
            prev_block: tip.hash,
            merkle_root: cb_txid,
            final_sapling_root: fixture.ctx.chainstate.sapling_root().unwrap(),
            time: next_time,
            bits: next_bits,
            nonce: [0u8; 32],
            solution: Vec::new(),
            nodes_collateral: OutPoint::null(),
            block_sig: Vec::new(),
        };
        let mut hb = WriteBatch::new();
        fixture
            .ctx
            .chainstate
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&next_header),
                &fixture.ctx.chain_params.consensus,
                &mut hb,
                false,
            )
            .unwrap();
        fixture.ctx.chainstate.commit_batch(hb).unwrap();
        let next_block = Block {
            header: next_header,
            transactions: vec![cb],
        };
        let next_bytes = next_block.consensus_encode().unwrap();
        let b_next = fixture
            .ctx
            .chainstate
            .connect_block(
                &next_block,
                next_height,
                fixture.ctx.chain_params.as_ref(),
                &fixture.ctx.mempool_flags,
                true,
                None,
                None,
                Some(next_bytes.as_slice()),
                None,
            )
            .unwrap();
        fixture.ctx.chainstate.commit_batch(b_next).unwrap();

        let new_tip = fixture.ctx.chainstate.best_block().unwrap().unwrap();
        assert_ne!(new_tip.hash, tip.hash);
        let (_, root_after_tip) = build_header_checkpoint_proof(
            fixture.ctx.as_ref(),
            42,
            100,
            new_tip.height,
            new_tip.hash,
        )
        .expect("cp proof after tip advance");
        assert_eq!(root_after_tip, root2);
        assert_eq!(fixture.ctx.header_cp_cache.stats(), (1, 3, 3));

        // 3. Bounded cache capacity evicts LRU entries cleanly.
        let tiny_cache = HeaderCheckpointCache::new(2, 1024 * 1024);
        let t = Arc::new(CachedHeaderMerkleTree::build(&hashes_100[..=4]));
        tiny_cache.insert(4, [1u8; 32], Arc::clone(&t));
        tiny_cache.insert(4, [2u8; 32], Arc::clone(&t));
        assert!(tiny_cache.get(4, [1u8; 32]).is_some()); // touch [1u8; 32]
        tiny_cache.insert(4, [3u8; 32], Arc::clone(&t)); // evicts [2u8; 32]
        assert_eq!(tiny_cache.stats().2, 2);
        assert!(tiny_cache.get(4, [1u8; 32]).is_some());
        assert!(tiny_cache.get(4, [2u8; 32]).is_none());
    }

    #[test]
    fn electrum_h4_m18_m19_dl8_dl9_dl10_hardening_guards() {
        // 1. M18: IPv6 /64 bucketing for per-IP connections & costs + global cost budget.
        let v6_a: IpAddr = "2001:db8:abcd:1::1".parse().unwrap();
        let v6_b: IpAddr = "2001:db8:abcd:1::ffff".parse().unwrap();
        let v6_other: IpAddr = "2001:db8:abcd:2::1".parse().unwrap();
        assert_eq!(rate_limit_ip_key(v6_a), rate_limit_ip_key(v6_b));
        assert_ne!(rate_limit_ip_key(v6_a), rate_limit_ip_key(v6_other));

        let conn_tracker = Arc::new(PerIpConnTracker::new(2));
        let g1 = PerIpConnPermit::try_acquire(Arc::clone(&conn_tracker), v6_a).expect("slot 1");
        let g2 = PerIpConnPermit::try_acquire(Arc::clone(&conn_tracker), v6_b).expect("slot 2");
        assert!(
            PerIpConnPermit::try_acquire(Arc::clone(&conn_tracker), v6_b).is_none(),
            "same IPv6 /64 must share connection cap"
        );
        let g3 = PerIpConnPermit::try_acquire(Arc::clone(&conn_tracker), v6_other)
            .expect("distinct /64 unaffected");
        drop((g1, g2, g3));

        let cost_tracker = PerIpCostTracker::new_with_global(100.0, 10.0, 120.0, 10.0);
        let now = Instant::now();
        assert!(cost_tracker.try_consume_at(v6_a, 60.0, now));
        assert!(
            !cost_tracker.try_consume_at(v6_b, 50.0, now),
            "same IPv6 /64 must share per-IP cost bucket"
        );
        // Global budget (120) blocks another /64 from consuming 70 when 60 was already spent.
        assert!(
            !cost_tracker.try_consume_at(v6_other, 70.0, now),
            "global cost budget must bound total spend across distinct clients"
        );
        assert!(cost_tracker.try_consume_at(v6_other, 50.0, now));

        // 2. H4 & M19: Proportional cp_height pricing and response byte cost accounting.
        let base_cost = electrum_method_cost("blockchain.block.header", &[json!(10), json!(0)]);
        let cp_cost = electrum_method_cost("blockchain.block.header", &[json!(10), json!(500_000)]);
        assert!(
            cp_cost > base_cost + 50.0,
            "cp_height must increase request cost proportionally"
        );
        let small_batch_cost =
            electrum_method_cost("blockchain.block.headers", &[json!(0), json!(10), json!(0)]);
        let big_cp_headers_cost = electrum_method_cost(
            "blockchain.block.headers",
            &[json!(0), json!(10), json!(200_000)],
        );
        assert!(big_cp_headers_cost > small_batch_cost + 15.0);

        // Byte-proportional post-response cost debit drains bucket without panicking.
        // 256 KiB costs (262144 - 4096) / 8192 = 31.5 tokens from the 100.0 bucket.
        let byte_tracker = PerIpCostTracker::new(100.0, 1.0);
        let mut conn_bucket = CostBucket::new_at(100.0, 1.0, Instant::now());
        let ip4: IpAddr = "198.51.100.7".parse().unwrap();
        charge_response_byte_cost(&mut conn_bucket, &byte_tracker, ip4, 256 * 1024);
        assert!(
            !byte_tracker.try_consume_at(ip4, 75.0, Instant::now()),
            "large response byte debit must reduce remaining token budget"
        );
        assert!(
            byte_tracker.try_consume_at(ip4, 60.0, Instant::now()),
            "remaining budget after debit should still satisfy smaller requests"
        );

        // 3. M19: Single-flight checkpoint tree build deduplicates concurrent identical misses.
        let sf_cache = HeaderCheckpointCache::new(8, 1024 * 1024);
        let tip = [0x42u8; 32];
        let flight = match sf_cache.acquire_or_wait(100, tip).expect("first build") {
            CpCacheLookup::Build(f) => f,
            _ => panic!("expected Build"),
        };
        assert_eq!(sf_cache.build_count(), 1);
        let waiter = match sf_cache
            .acquire_or_wait(100, tip)
            .expect("concurrent waiter")
        {
            CpCacheLookup::Wait(w) => w,
            _ => panic!("expected Wait for in-flight identical cp_height"),
        };
        assert_eq!(
            sf_cache.build_count(),
            1,
            "concurrent identical cp_height must single-flight instead of duplicating build"
        );
        let tree = Arc::new(CachedHeaderMerkleTree::build(&[[0x11u8; 32]; 4]));
        sf_cache.insert(100, tip, Arc::clone(&tree));
        let guard = CpBuildGuard {
            cache: &sf_cache,
            key: (100, tip),
            flight,
            completed: false,
        };
        guard.finish(Ok(Arc::clone(&tree)));
        let awaited = waiter.wait().expect("waiter receives shared tree");
        assert_eq!(awaited.levels.last(), tree.levels.last());

        // 4. D-L9 & D-L10: Esplora POST CSRF checks, nosniff header, and Electrum HTTP prefix rejection.
        let bound: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert!(validate_esplora_post_csrf(None, None, None, bound).is_ok());
        assert!(validate_esplora_post_csrf(
            Some("https://evil.example"),
            None,
            Some("127.0.0.1:8080"),
            bound
        )
        .is_err());
        assert!(validate_esplora_post_csrf(
            None,
            Some("cross-site"),
            Some("127.0.0.1:8080"),
            bound
        )
        .is_err());
        assert!(validate_esplora_post_csrf(
            Some("http://127.0.0.1:8080"),
            Some("same-origin"),
            Some("127.0.0.1:8080"),
            bound
        )
        .is_ok());

        let http_resp = format_http_response(&EsploraResponse::ok_text("ok"));
        let resp_str = String::from_utf8_lossy(&http_resp);
        assert!(
            resp_str.contains("X-Content-Type-Options: nosniff"),
            "standalone Esplora responses must include X-Content-Type-Options: nosniff"
        );

        assert!(looks_like_http_request_line("GET / HTTP/1.1"));
        assert!(looks_like_http_request_line("POST /tx HTTP/1.1"));
        assert!(looks_like_http_request_line("OPTIONS / HTTP/1.1"));
        assert!(!looks_like_http_request_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"server.ping","params":[]}"#
        ));

        // 5. D-L8: Esplora expensive routes carry elevated cost.
        assert!(esplora_route_cost("GET", "/tx/deadbeef") >= 8.0);
        assert!(esplora_route_cost("GET", "/address/t1abc/txs") >= 25.0);
    }

    #[test]
    fn electrum_headers_response_byte_cap_and_streaming_batch_limit() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let fixture = build_regtest_fixture(ChainStateOptions::full());
        let tip = fixture.ctx.chainstate.best_block().unwrap().unwrap();
        let total_headers = (tip.height + 1) as u64;

        // H4: `blockchain.block.headers` returns clean capped JSON respecting MAX_BLOCK_HEADERS_RAW_BYTES.
        let mut session = ElectrumSessionState::default();
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "blockchain.block.headers",
            "params": [0, 2016]
        });
        let mut conn_bucket = CostBucket::new_at(500.0, 100.0, Instant::now());
        let ip_tracker = PerIpCostTracker::new(500.0, 100.0);
        let client_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let resp = rt
            .block_on(dispatch_electrum_object(
                req,
                &fixture.ctx,
                &mut session,
                &mut conn_bucket,
                &ip_tracker,
                client_ip,
            ))
            .expect("headers response");
        let res = &resp["result"];
        let hex_len = res["hex"].as_str().unwrap().len();
        assert!(hex_len <= MAX_BLOCK_HEADERS_RAW_BYTES * 2);
        let returned = res["count"].as_u64().unwrap();
        assert!(returned >= 1 && returned <= total_headers);

        // Verify Electrum TCP handler closes immediately on an HTTP request line (D-L9),
        // and streams batch responses over a real loopback TCP socket (H4).
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (_tx, shutdown_rx) = watch::channel(false);
            let ctx = Arc::clone(&fixture.ctx);
            let cost_tracker = Arc::new(PerIpCostTracker::new(500.0, 100.0));
            let srv = tokio::spawn(async move {
                let (stream, peer) = listener.accept().await.unwrap();
                let _ = handle_electrum_connection(
                    stream,
                    peer.ip(),
                    ctx,
                    Duration::from_secs(5),
                    Duration::from_millis(50),
                    cost_tracker,
                    shutdown_rx,
                )
                .await;
            });

            let mut client = TcpStream::connect(addr).await.unwrap();
            client
                .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            srv.await.unwrap();
            let mut reply = Vec::new();
            client.read_to_end(&mut reply).await.unwrap();
            assert!(
                reply.is_empty(),
                "Electrum TCP connection must close immediately without replying to HTTP requests"
            );

            // Also verify a streaming batch JSON-RPC request returns a valid JSON array.
            let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr2 = listener2.local_addr().unwrap();
            let (tx2, shutdown_rx2) = watch::channel(false);
            let ctx2 = Arc::clone(&fixture.ctx);
            let cost_tracker2 = Arc::new(PerIpCostTracker::new(500.0, 100.0));
            let srv2 = tokio::spawn(async move {
                let (stream, peer) = listener2.accept().await.unwrap();
                let _ = handle_electrum_connection(
                    stream,
                    peer.ip(),
                    ctx2,
                    Duration::from_secs(5),
                    Duration::from_millis(50),
                    cost_tracker2,
                    shutdown_rx2,
                )
                .await;
            });
            let mut client2 = TcpStream::connect(addr2).await.unwrap();
            client2
                .write_all(
                    b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server.ping\",\"params\":[]},{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"server.ping\",\"params\":[]}]\n",
                )
                .await
                .unwrap();
            let _ = client2.shutdown().await;
            srv2.await.unwrap();
            drop(tx2);
            let mut batch_reply = Vec::new();
            client2.read_to_end(&mut batch_reply).await.unwrap();
            let parsed: Value = serde_json::from_slice(&batch_reply).expect("valid batch json");
            assert_eq!(parsed.as_array().map(|a| a.len()), Some(2));
        });
    }
}
