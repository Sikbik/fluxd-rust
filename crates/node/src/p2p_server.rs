use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::index_readiness::SecondaryIndex;
use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::constants::{CMPHEADERS_VERSION, MAX_CMPCTBLOCK_DEPTH};
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::{Block, BlockHeader, CompactBlockHeader};
use fluxd_primitives::compact_block::{BlockTransactions, CompactBlock};
use fluxd_primitives::transaction::Transaction;
use fluxd_storage::KeyValueStore;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot, watch, Semaphore};
use tokio::time::{timeout, Duration};

use crate::mempool::{self, PeerVerifyBudget, TxVerifyLimiter};
use crate::p2p::{
    build_addr_entries_payload, build_addrv2_entries_payload, build_blocktxn_payload,
    build_cfcheckpt_payload, build_cfheaders_payload, build_cfilter_payload,
    build_cmpctblock_payload, build_cmpheaders_payload, build_headers_payload, build_inv_payload,
    build_tor_v3_addrv2_payload, parse_addr_with_services, parse_addrv2_full, parse_feefilter,
    parse_getblocktxn, parse_getcfcheckpt, parse_getcfheaders, parse_getcfilters, parse_getheaders,
    parse_inv, parse_reject, parse_sendcmpct, CFCheckpt, CFHeaders, CFilter, Peer, PeerKind,
    BIP157_CFCHECKPT_INTERVAL, BIP157_FILTER_TYPE_BASIC, BIP157_MAX_CFHEADERS_RANGE,
    BIP157_MAX_CFILTERS_RANGE, MAX_CMPHEADERS_RESULTS, MSG_BLOCK, MSG_CMPCT_BLOCK, MSG_TX,
    NODE_P2P_V2,
};
use crate::peer_book::{canonical_ip, peer_netgroup, MisbehaviorOutcome, PeerNetgroup};
use crate::stats::MempoolMetrics;

/// Optional Tor onion mesh context passed to the inbound P2P server ONLY when Tor/proxy mode is
/// active. Clearnet runs pass `None` so `.onion` peers are never read, stored, or gossiped.
#[derive(Clone)]
pub struct InboundOnionContext {
    pub onion_book: Arc<crate::tor_control::OnionAddrBook>,
    pub local_onion: Option<crate::tor_control::SharedLocalOnionEndpoint>,
}

const INBOUND_PING_INTERVAL_SECS: u64 = 120;
const INBOUND_READ_TIMEOUT_SECS: u64 = 240;
const MAX_INBOUND_PER_IP: usize = 4;
const MAX_INBOUND_PER_NETGROUP: usize = 8;
const MAX_INBOUND_LOOPBACK: usize = 48;
pub(crate) const PEER_MISBEHAVIOR_BAN_THRESHOLD: u32 = 100;
pub(crate) const PEER_MISBEHAVIOR_BAN_SECS: u64 = 900;
const INBOUND_MISBEHAVIOR_DECAY_INTERVAL_SECS: u64 =
    crate::peer_book::MISBEHAVIOR_DECAY_INTERVAL_SECS;
const INBOUND_MISBEHAVIOR_DECAY_POINTS: u32 = crate::peer_book::MISBEHAVIOR_DECAY_POINTS;
const MAX_INBOUND_GETDATA: usize = 256;
const MAX_INBOUND_ADDR: usize = 1000;
const TX_GETDATA_BATCH: usize = 128;
const TX_KNOWN_CAP: usize = 50_000;
const MAX_INBOUND_TX_REQUEST: usize = 2048;
const INBOUND_RATE_WINDOW_SECS: u64 = 10;
const INBOUND_MAX_BYTES_SENT_PER_WINDOW: usize = 32 * 1024 * 1024;
const INBOUND_MAX_BYTES_RECV_PER_WINDOW: usize = 16 * 1024 * 1024;
const INBOUND_ADDR_BUCKET_MAX: f64 = 1000.0;
const INBOUND_ADDR_RATE_PER_SEC: f64 = 0.1;
const CFCHECKPT_CACHE_CAPACITY: usize = 64;

#[derive(Default)]
struct CfCheckptCacheInner {
    entries: HashMap<(u8, Hash256, Hash256), (u64, Arc<Vec<Hash256>>)>,
    clock: u64,
    #[cfg(test)]
    hits: u64,
    #[cfg(test)]
    misses: u64,
}

/// Bounded LRU cache of BIP 157 `cfcheckpt` filter header lists keyed by
/// `(filter_type, stop_hash, tip_hash)` so repeated P2P requests avoid O(height) DB scans
/// while tip advances and reorgs invalidate stale entries automatically.
struct CfCheckptCache {
    capacity: usize,
    inner: Mutex<CfCheckptCacheInner>,
}

impl Default for CfCheckptCache {
    fn default() -> Self {
        Self::new(CFCHECKPT_CACHE_CAPACITY)
    }
}

impl CfCheckptCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(CfCheckptCacheInner::default()),
        }
    }

    fn get(
        &self,
        filter_type: u8,
        stop_hash: Hash256,
        tip_hash: Hash256,
    ) -> Option<Arc<Vec<Hash256>>> {
        let mut guard = self.inner.lock().ok()?;
        let key = (filter_type, stop_hash, tip_hash);
        if guard.entries.contains_key(&key) {
            guard.clock = guard.clock.saturating_add(1);
            let tick = guard.clock;
            #[cfg(test)]
            {
                guard.hits = guard.hits.saturating_add(1);
            }
            if let Some((last_used, headers)) = guard.entries.get_mut(&key) {
                *last_used = tick;
                return Some(Arc::clone(headers));
            }
        }
        #[cfg(test)]
        {
            guard.misses = guard.misses.saturating_add(1);
        }
        None
    }

    fn insert(
        &self,
        filter_type: u8,
        stop_hash: Hash256,
        tip_hash: Hash256,
        headers: Arc<Vec<Hash256>>,
    ) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let key = (filter_type, stop_hash, tip_hash);
        if !guard.entries.contains_key(&key) && guard.entries.len() >= self.capacity {
            if let Some(oldest_key) = guard
                .entries
                .iter()
                .min_by_key(|(_, (last_used, _))| *last_used)
                .map(|(k, _)| *k)
            {
                guard.entries.remove(&oldest_key);
            }
        }
        guard.clock = guard.clock.saturating_add(1);
        let tick = guard.clock;
        guard.entries.insert(key, (tick, headers));
    }

    #[cfg(test)]
    fn stats(&self) -> (u64, u64, usize) {
        let guard = self.inner.lock().expect("cfcheckpt cache lock");
        (guard.hits, guard.misses, guard.entries.len())
    }
}

pub(crate) struct InboundAddrRateLimiter {
    tokens: f64,
    last_refill: Instant,
}

impl InboundAddrRateLimiter {
    pub(crate) fn new() -> Self {
        Self::new_at(Instant::now())
    }

    pub(crate) fn new_at(now: Instant) -> Self {
        Self {
            tokens: INBOUND_ADDR_BUCKET_MAX,
            last_refill: now,
        }
    }

    pub(crate) fn allow(&mut self, requested: usize) -> usize {
        self.allow_at(requested, Instant::now())
    }

    pub(crate) fn allow_at(&mut self, requested: usize, now: Instant) -> usize {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens =
                (self.tokens + elapsed * INBOUND_ADDR_RATE_PER_SEC).min(INBOUND_ADDR_BUCKET_MAX);
            self.last_refill = now;
        }
        let available = self.tokens.floor().max(0.0) as usize;
        let allowed = requested.min(available);
        self.tokens = (self.tokens - allowed as f64).max(0.0);
        allowed
    }
}

pub(crate) struct InboundRateLimiter {
    window_start: Instant,
    bytes_sent: usize,
    bytes_recv: usize,
}

impl InboundRateLimiter {
    pub(crate) fn new() -> Self {
        Self {
            window_start: Instant::now(),
            bytes_sent: 0,
            bytes_recv: 0,
        }
    }

    fn reset_if_needed(&mut self) {
        if self.window_start.elapsed() >= Duration::from_secs(INBOUND_RATE_WINDOW_SECS) {
            self.window_start = Instant::now();
            self.bytes_sent = 0;
            self.bytes_recv = 0;
        }
    }

    pub(crate) fn note_recv(&mut self, bytes: usize) -> Result<(), String> {
        self.reset_if_needed();
        self.bytes_recv = self.bytes_recv.saturating_add(bytes);
        if self.bytes_recv > INBOUND_MAX_BYTES_RECV_PER_WINDOW {
            return Err("peer rate limit exceeded (recv)".to_string());
        }
        Ok(())
    }

    pub(crate) fn note_send(&mut self, bytes: usize) -> Result<(), String> {
        self.reset_if_needed();
        self.bytes_sent = self.bytes_sent.saturating_add(bytes);
        if self.bytes_sent > INBOUND_MAX_BYTES_SENT_PER_WINDOW {
            return Err("peer rate limit exceeded (send)".to_string());
        }
        Ok(())
    }
}

pub(crate) async fn send_message_limited(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    command: &str,
    payload: &[u8],
) -> Result<(), String> {
    limiter.note_send(payload.len().saturating_add(24))?;
    peer.send_message(command, payload).await
}

pub(crate) async fn send_inv_tx_limited(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    hashes: &[Hash256],
) -> Result<(), String> {
    let payload = build_inv_payload(hashes, MSG_TX);
    send_message_limited(peer, limiter, "inv", &payload).await
}

fn canonical_peer_ip(ip: IpAddr) -> IpAddr {
    canonical_ip(ip)
}

#[derive(Debug)]
struct InboundPeerSlot {
    id: u64,
    ip: IpAddr,
    netgroup: PeerNetgroup,
    remote_addr: SocketAddr,
    connected_at: Instant,
    last_valid_tx: Option<Instant>,
    last_valid_block: Option<Instant>,
    valid_tx_count: u64,
    evict_tx: Option<oneshot::Sender<()>>,
}

struct InboundSlotTable {
    active: HashMap<u64, InboundPeerSlot>,
    per_ip: HashMap<IpAddr, usize>,
    per_netgroup: HashMap<PeerNetgroup, usize>,
    next_id: u64,
}

impl InboundSlotTable {
    fn new() -> Self {
        Self {
            active: HashMap::new(),
            per_ip: HashMap::new(),
            per_netgroup: HashMap::new(),
            next_id: 0,
        }
    }

    fn decrement_counts(&mut self, ip: IpAddr, netgroup: PeerNetgroup) {
        if netgroup != PeerNetgroup::Loopback {
            if let Some(count) = self.per_ip.get_mut(&ip) {
                if *count <= 1 {
                    self.per_ip.remove(&ip);
                } else {
                    *count -= 1;
                }
            }
        }
        if let Some(count) = self.per_netgroup.get_mut(&netgroup) {
            if *count <= 1 {
                self.per_netgroup.remove(&netgroup);
            } else {
                *count -= 1;
            }
        }
    }
}

/// Manages inbound connection admission across per-IP, `/16` IPv4, `/64` IPv6, and bounded
/// Tor loopback caps, plus useful-peer-protecting eviction when inbound slots are full.
struct InboundSlotManager {
    max_inbound: usize,
    max_per_ip: usize,
    max_per_netgroup: usize,
    max_loopback: usize,
    table: Mutex<InboundSlotTable>,
}

struct InboundSlotPermit {
    id: u64,
    manager: Arc<InboundSlotManager>,
}

impl InboundSlotPermit {
    fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for InboundSlotPermit {
    fn drop(&mut self) {
        self.manager.release(self.id);
    }
}

struct InboundAdmitResult {
    permit: InboundSlotPermit,
    evict_rx: oneshot::Receiver<()>,
    evicted_peer: Option<(SocketAddr, oneshot::Sender<()>)>,
}

impl InboundSlotManager {
    fn new(max_inbound: usize, max_loopback: usize) -> Arc<Self> {
        Self::with_limits(
            max_inbound,
            MAX_INBOUND_PER_IP,
            MAX_INBOUND_PER_NETGROUP,
            max_loopback,
        )
    }

    fn with_limits(
        max_inbound: usize,
        max_per_ip: usize,
        max_per_netgroup: usize,
        max_loopback: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            max_inbound: max_inbound.max(1),
            max_per_ip: max_per_ip.max(1),
            max_per_netgroup: max_per_netgroup.max(1),
            max_loopback: max_loopback.max(1),
            table: Mutex::new(InboundSlotTable::new()),
        })
    }

    #[cfg(test)]
    fn try_admit(
        self: &Arc<Self>,
        remote_addr: SocketAddr,
        now: Instant,
    ) -> Result<InboundAdmitResult, &'static str> {
        self.try_admit_with_total(remote_addr, now, 0, self.max_inbound, false)
    }

    fn try_admit_with_total(
        self: &Arc<Self>,
        remote_addr: SocketAddr,
        now: Instant,
        total_connections: usize,
        max_total_connections: usize,
        netgroup_throttled: bool,
    ) -> Result<InboundAdmitResult, &'static str> {
        let ip = canonical_peer_ip(remote_addr.ip());
        let netgroup = peer_netgroup(ip);
        let mut table = self
            .table
            .lock()
            .map_err(|_| "inbound slot table lock poisoned")?;

        if netgroup == PeerNetgroup::Loopback {
            let loop_count = table.per_netgroup.get(&netgroup).copied().unwrap_or(0);
            if loop_count >= self.max_loopback.min(self.max_inbound) {
                return Err("loopback inbound connection cap reached");
            }
        } else {
            let ip_count = table.per_ip.get(&ip).copied().unwrap_or(0);
            if ip_count >= self.max_per_ip {
                return Err("per-IP inbound connection cap reached");
            }
            let ng_count = table.per_netgroup.get(&netgroup).copied().unwrap_or(0);
            let effective_ng_cap = if netgroup_throttled {
                1
            } else {
                self.max_per_netgroup
            };
            if ng_count >= effective_ng_cap {
                return Err(if netgroup_throttled {
                    "throttled netgroup inbound connection cap reached"
                } else {
                    "per-netgroup inbound connection cap reached"
                });
            }
        }

        let mut evicted_peer = None;
        if table.active.len() >= self.max_inbound || total_connections >= max_total_connections {
            let Some(victim_id) = select_eviction_candidate(&table.active, &table.per_netgroup)
            else {
                return Err("inbound capacity reached with no evictable peer");
            };
            if let Some(mut victim) = table.active.remove(&victim_id) {
                table.decrement_counts(victim.ip, victim.netgroup);
                if let Some(tx) = victim.evict_tx.take() {
                    evicted_peer = Some((victim.remote_addr, tx));
                }
            }
        }

        table.next_id = table.next_id.saturating_add(1);
        let id = table.next_id;
        let (evict_tx, evict_rx) = oneshot::channel();
        table.active.insert(
            id,
            InboundPeerSlot {
                id,
                ip,
                netgroup,
                remote_addr,
                connected_at: now,
                last_valid_tx: None,
                last_valid_block: None,
                valid_tx_count: 0,
                evict_tx: Some(evict_tx),
            },
        );
        if netgroup != PeerNetgroup::Loopback {
            *table.per_ip.entry(ip).or_insert(0) += 1;
        }
        *table.per_netgroup.entry(netgroup).or_insert(0) += 1;

        Ok(InboundAdmitResult {
            permit: InboundSlotPermit {
                id,
                manager: Arc::clone(self),
            },
            evict_rx,
            evicted_peer,
        })
    }

    fn note_valid_tx(&self, slot_id: u64, now: Instant) {
        if let Ok(mut table) = self.table.lock() {
            if let Some(slot) = table.active.get_mut(&slot_id) {
                slot.last_valid_tx = Some(now);
                slot.valid_tx_count = slot.valid_tx_count.saturating_add(1);
            }
        }
    }

    #[allow(dead_code)]
    fn note_valid_block(&self, slot_id: u64, now: Instant) {
        if let Ok(mut table) = self.table.lock() {
            if let Some(slot) = table.active.get_mut(&slot_id) {
                slot.last_valid_block = Some(now);
            }
        }
    }

    fn release(&self, slot_id: u64) {
        if let Ok(mut table) = self.table.lock() {
            if let Some(slot) = table.active.remove(&slot_id) {
                table.decrement_counts(slot.ip, slot.netgroup);
            }
        }
    }

    #[cfg(test)]
    fn active_count(&self) -> usize {
        self.table.lock().map(|t| t.active.len()).unwrap_or(0)
    }
}

/// Selects one inbound peer to evict when at capacity while protecting useful peers:
/// 1. Peers that most recently relayed valid blocks.
/// 2. Peers that most recently relayed valid transactions.
/// 3. Longest-lived peers (half of remaining candidates).
/// 4. Among remaining unprotected peers, picks the youngest peer from the most crowded netgroup
///    so diverse single-peer netgroups are preserved ahead of duplicate-netgroup slots.
fn select_eviction_candidate(
    active: &HashMap<u64, InboundPeerSlot>,
    netgroup_counts: &HashMap<PeerNetgroup, usize>,
) -> Option<u64> {
    if active.is_empty() {
        return None;
    }
    let total = active.len();
    let mut candidates: Vec<&InboundPeerSlot> = active.values().collect();

    // 1. Protect peers that recently relayed valid blocks (up to 4, scaled for small pools).
    let protect_blocks = if total >= 4 {
        4.min((total / 6).max(1))
    } else {
        0
    };
    if protect_blocks > 0 {
        let mut block_relayers: Vec<(Instant, u64)> = candidates
            .iter()
            .filter_map(|slot| slot.last_valid_block.map(|ts| (ts, slot.id)))
            .collect();
        block_relayers.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let protected: HashSet<u64> = block_relayers
            .into_iter()
            .take(protect_blocks.min(candidates.len().saturating_sub(1)))
            .map(|(_, id)| id)
            .collect();
        candidates.retain(|slot| !protected.contains(&slot.id));
    }
    if candidates.len() <= 1 {
        return candidates.first().map(|slot| slot.id);
    }

    // 2. Protect peers that recently relayed valid transactions (up to 4, scaled for small pools).
    let protect_txs = if total >= 3 {
        4.min((total / 4).max(1))
    } else {
        0
    };
    if protect_txs > 0 {
        let mut tx_relayers: Vec<(Instant, u64, u64)> = candidates
            .iter()
            .filter_map(|slot| {
                slot.last_valid_tx
                    .map(|ts| (ts, slot.valid_tx_count, slot.id))
            })
            .collect();
        tx_relayers.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let protected: HashSet<u64> = tx_relayers
            .into_iter()
            .take(protect_txs.min(candidates.len().saturating_sub(1)))
            .map(|(_, _, id)| id)
            .collect();
        candidates.retain(|slot| !protected.contains(&slot.id));
    }
    if candidates.len() <= 1 {
        return candidates.first().map(|slot| slot.id);
    }

    // 3. Protect longest-lived peers (half of the remaining pool).
    candidates.sort_by(|a, b| {
        a.connected_at
            .cmp(&b.connected_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let protect_uptime = (candidates.len() / 2).min(candidates.len().saturating_sub(1));
    let unprotected = &candidates[protect_uptime..];
    if unprotected.is_empty() {
        return candidates.last().map(|slot| slot.id);
    }

    // 4. Target the netgroup with the highest total connection share (preserving diverse
    //    single-peer netgroups), evicting the youngest least-productive peer in that group.
    unprotected
        .iter()
        .max_by(|a, b| {
            let ng_a = netgroup_counts.get(&a.netgroup).copied().unwrap_or(1);
            let ng_b = netgroup_counts.get(&b.netgroup).copied().unwrap_or(1);
            ng_a.cmp(&ng_b)
                .then_with(|| a.connected_at.cmp(&b.connected_at))
                .then_with(|| b.valid_tx_count.cmp(&a.valid_tx_count))
                .then_with(|| a.id.cmp(&b.id))
        })
        .map(|slot| slot.id)
}

pub(crate) struct InboundMisbehavior {
    score: u32,
    last_decay: Instant,
    remote_ip: IpAddr,
    peer_book: Arc<crate::peer_book::HeaderPeerBook>,
}

impl InboundMisbehavior {
    pub(crate) fn new(remote_ip: IpAddr, peer_book: Arc<crate::peer_book::HeaderPeerBook>) -> Self {
        let now = Instant::now();
        Self {
            score: 0,
            last_decay: now,
            remote_ip: canonical_peer_ip(remote_ip),
            peer_book,
        }
    }

    fn decay_local_at(&mut self, now: Instant) {
        let elapsed_secs = now.saturating_duration_since(self.last_decay).as_secs();
        let intervals = elapsed_secs / INBOUND_MISBEHAVIOR_DECAY_INTERVAL_SECS;
        if intervals > 0 {
            let decay = intervals
                .saturating_mul(u64::from(INBOUND_MISBEHAVIOR_DECAY_POINTS))
                .min(u64::from(u32::MAX)) as u32;
            self.score = self.score.saturating_sub(decay);
            if self.score == 0 {
                self.last_decay = now;
            } else {
                self.last_decay +=
                    Duration::from_secs(intervals * INBOUND_MISBEHAVIOR_DECAY_INTERVAL_SECS);
            }
        }
    }

    pub(crate) fn record(&mut self, points: u32, reason: &str) -> Result<(), String> {
        self.record_at(points, reason, Instant::now())
    }

    pub(crate) fn record_at(
        &mut self,
        points: u32,
        reason: &str,
        now: Instant,
    ) -> Result<(), String> {
        if self.remote_ip.is_loopback() {
            self.decay_local_at(now);
            if self.score == 0 {
                self.last_decay = now;
            }
            self.score = self.score.saturating_add(points);
            let global_throttled = self.peer_book.record_loopback_misbehavior_at(points, now);
            if self.score >= PEER_MISBEHAVIOR_BAN_THRESHOLD
                || (global_throttled && self.score >= 40)
            {
                log_warn!(
                    "Disconnecting loopback peer {} without IP ban (misbehavior={}: {}, global_throttled={})",
                    self.remote_ip,
                    self.score,
                    reason,
                    global_throttled
                );
                return Err(format!("inbound peer disconnected ({reason})"));
            }
            return Ok(());
        }

        match self.peer_book.record_misbehavior_at(
            self.remote_ip,
            points,
            PEER_MISBEHAVIOR_BAN_THRESHOLD,
            PEER_MISBEHAVIOR_BAN_SECS,
            now,
        ) {
            MisbehaviorOutcome::Ok { score } => {
                self.score = score;
                Ok(())
            }
            MisbehaviorOutcome::DisconnectLoopback { .. } => {
                Err(format!("inbound peer disconnected ({reason})"))
            }
            MisbehaviorOutcome::BannedIp { score } => {
                self.score = score;
                log_warn!(
                    "Banning peer {} for {}s (cumulative misbehavior={}: {})",
                    self.remote_ip,
                    PEER_MISBEHAVIOR_BAN_SECS,
                    score,
                    reason
                );
                Err(format!("inbound peer banned ({reason})"))
            }
            MisbehaviorOutcome::BannedNetgroup {
                ip_score,
                netgroup_score,
            } => {
                self.score = ip_score;
                log_warn!(
                    "Banning peer {} and throttling netgroup inbound slots for {}s (ip_misbehavior={}, netgroup_misbehavior={}: {})",
                    self.remote_ip,
                    PEER_MISBEHAVIOR_BAN_SECS,
                    ip_score,
                    netgroup_score,
                    reason
                );
                Err(format!("inbound peer banned ({reason})"))
            }
        }
    }
}

pub(crate) fn default_tx_verify_concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(2, 8))
        .unwrap_or(4)
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_inbound_p2p<S: KeyValueStore + Send + Sync + 'static>(
    listener: TcpListener,
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
    onion_ctx: Option<InboundOnionContext>,
    peer_book: Arc<crate::peer_book::HeaderPeerBook>,
    peer_registry: Arc<crate::p2p::PeerRegistry>,
    net_totals: Arc<crate::p2p::NetTotals>,
    max_connections: usize,
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_policy: Arc<mempool::MempoolPolicy>,
    mempool_metrics: Arc<MempoolMetrics>,
    fee_estimator: Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: ValidationFlags,
    tx_announce: broadcast::Sender<Hash256>,
    block_announce: broadcast::Sender<Hash256>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let local_addr = listener.local_addr().ok();
    if let Some(addr) = local_addr {
        log_info!("P2P listening on {}", addr);
    } else {
        log_info!("P2P listening");
    }

    let conn_semaphore = Arc::new(Semaphore::new(max_connections.max(1).saturating_add(16)));
    let slot_manager = InboundSlotManager::new(max_connections.max(1), MAX_INBOUND_LOOPBACK);
    let verify_limiter = Arc::new(TxVerifyLimiter::default());
    let verify_semaphore = Arc::new(Semaphore::new(default_tx_verify_concurrency()));
    let cfcheckpt_cache = Arc::new(CfCheckptCache::default());

    loop {
        let (stream, remote_addr) = tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
                continue;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        log_warn!("p2p accept failed: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                }
            }
        };

        let canonical_ip = canonical_peer_ip(remote_addr.ip());
        if peer_book.is_ip_banned(canonical_ip) {
            log_debug!("Refusing banned inbound peer {}", remote_addr);
            drop(stream);
            continue;
        }
        if canonical_ip.is_loopback() && peer_book.is_loopback_throttled() {
            log_debug!(
                "Throttling loopback inbound peer {} due to global Tor loopback misbehavior budget",
                remote_addr
            );
            drop(stream);
            continue;
        }

        let Ok(conn_permit) = Arc::clone(&conn_semaphore).try_acquire_owned() else {
            log_debug!(
                "Refusing inbound peer {}: task concurrency limit reached ({})",
                remote_addr,
                max_connections
            );
            drop(stream);
            continue;
        };

        let total_connections = net_totals.snapshot().connections;
        let netgroup_throttled = peer_book.is_netgroup_throttled(canonical_ip);
        let admit = match slot_manager.try_admit_with_total(
            remote_addr,
            Instant::now(),
            total_connections,
            max_connections.max(1),
            netgroup_throttled,
        ) {
            Ok(admit) => admit,
            Err(reason) => {
                log_debug!("Refusing inbound peer {}: {}", remote_addr, reason);
                drop(conn_permit);
                drop(stream);
                continue;
            }
        };
        if let Some((evicted_addr, evict_tx)) = admit.evicted_peer {
            log_debug!(
                "Evicting inbound peer {} to admit {}",
                evicted_addr,
                remote_addr
            );
            peer_registry.request_disconnect(evicted_addr);
            let _ = evict_tx.send(());
        }

        let slot_permit = admit.permit;
        let slot_id = slot_permit.id();
        let evict_rx = admit.evict_rx;
        let magic = params.message_start;
        let chainstate = Arc::clone(&chainstate);
        let params = Arc::clone(&params);
        let addr_book = Arc::clone(&addr_book);
        let onion_ctx = onion_ctx.clone();
        let peer_book = Arc::clone(&peer_book);
        let peer_registry = Arc::clone(&peer_registry);
        let net_totals = Arc::clone(&net_totals);
        let mempool = Arc::clone(&mempool);
        let mempool_policy = Arc::clone(&mempool_policy);
        let mempool_metrics = Arc::clone(&mempool_metrics);
        let fee_estimator = Arc::clone(&fee_estimator);
        let flags = flags.clone();
        let tx_announce = tx_announce.clone();
        let block_announce = block_announce.clone();
        let cfcheckpt_cache = Arc::clone(&cfcheckpt_cache);
        let verify_limiter = Arc::clone(&verify_limiter);
        let verify_semaphore = Arc::clone(&verify_semaphore);
        let slot_manager_peer = Arc::clone(&slot_manager);
        let peer_shutdown = shutdown.clone();

        tokio::spawn(async move {
            let _conn_permit = conn_permit;
            let _slot_permit = slot_permit;
            if let Err(err) = handle_inbound_peer(
                stream,
                remote_addr,
                slot_id,
                slot_manager_peer,
                evict_rx,
                magic,
                chainstate,
                params,
                addr_book,
                onion_ctx,
                peer_book,
                peer_registry,
                net_totals,
                mempool,
                mempool_policy,
                mempool_metrics,
                fee_estimator,
                flags,
                tx_announce,
                block_announce,
                cfcheckpt_cache,
                verify_limiter,
                verify_semaphore,
                peer_shutdown,
            )
            .await
            {
                log_debug!("inbound peer {} closed: {err}", remote_addr);
            }
        });
    }
    Ok(())
}

pub async fn bind_inbound_p2p(bind_addr: SocketAddr) -> Result<TcpListener, String> {
    TcpListener::bind(bind_addr).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::AddrInUse {
            format!(
                "P2P port {bind_addr} is already in use (another Flux node is already running).\n  • View live dashboard:            fluxd-rust tui\n  • Switch to full interactive TUI: fluxd-rust stop && fluxd-rust start"
            )
        } else {
            format!("failed to bind p2p listener {bind_addr}: {err}")
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_inbound_peer<S: KeyValueStore + Send + Sync + 'static>(
    stream: tokio::net::TcpStream,
    remote_addr: SocketAddr,
    slot_id: u64,
    slot_manager: Arc<InboundSlotManager>,
    mut evict_rx: oneshot::Receiver<()>,
    magic: [u8; 4],
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
    onion_ctx: Option<InboundOnionContext>,
    peer_book: Arc<crate::peer_book::HeaderPeerBook>,
    peer_registry: Arc<crate::p2p::PeerRegistry>,
    net_totals: Arc<crate::p2p::NetTotals>,
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_policy: Arc<mempool::MempoolPolicy>,
    mempool_metrics: Arc<MempoolMetrics>,
    fee_estimator: Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: ValidationFlags,
    tx_announce: broadcast::Sender<Hash256>,
    block_announce: broadcast::Sender<Hash256>,
    cfcheckpt_cache: Arc<CfCheckptCache>,
    verify_limiter: Arc<TxVerifyLimiter>,
    verify_semaphore: Arc<Semaphore>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let v2_enabled = peer_registry.v2_transport_enabled();
    let v2_only = peer_registry.v2_only();
    let handshake_timeout = Duration::from_secs(crate::DEFAULT_HANDSHAKE_TIMEOUT_SECS);
    let mut peer = Peer::accept_inbound(
        stream,
        remote_addr,
        magic,
        PeerKind::Relay,
        peer_registry,
        net_totals,
        v2_enabled,
        v2_only,
        handshake_timeout,
    )
    .await
    .map_err(|err| format!("transport handshake failed: {err}"))?;

    let start_height = crate::start_height(chainstate.as_ref()).unwrap_or(0);
    let handshake = timeout(handshake_timeout, peer.handshake(start_height)).await;
    match handshake {
        Ok(Ok(())) => {
            log_debug!(
                "Inbound peer {} connected (transport {}{} ver {} ua {})",
                remote_addr,
                peer.transport_protocol().as_str(),
                peer.v2_session_id_prefix()
                    .map(|sid| format!(" sid={sid}"))
                    .unwrap_or_default(),
                peer.remote_version(),
                peer.remote_user_agent(),
            );
        }
        Ok(Err(err)) => return Err(format!("handshake failed: {err}")),
        Err(_) => return Err("handshake timed out".to_string()),
    }

    let mut announce_rx = tx_announce.subscribe();
    let mut block_announce_rx = block_announce.subscribe();
    let mut known: HashSet<Hash256> = HashSet::new();
    let mut requested: HashSet<Hash256> = HashSet::new();
    let mut peer_fee_filter_per_kb: i64 = 0;
    let mut peer_prefers_headers = false;
    let mut peer_wants_cmpct_hb = false;
    let mut sent_getaddr = false;
    let mut onion_addrs_accepted: usize = 0;
    let mut limiter = InboundRateLimiter::new();
    let mut addr_limiter = InboundAddrRateLimiter::new();
    let mut misbehavior = InboundMisbehavior::new(remote_addr.ip(), peer_book);
    let mut verify_budget = PeerVerifyBudget::new();

    let _ = peer
        .send_feefilter(mempool_policy.min_relay_fee_per_kb)
        .await;
    if let Some(ctx) = onion_ctx.as_ref() {
        if peer.wants_addrv2() {
            if let Some(local_onion) = ctx.local_onion.as_ref().map(|ep| ep.get()) {
                let _ = peer
                    .send_self_onion_addr(
                        &local_onion.pubkey,
                        local_onion.port,
                        peer.local_services(),
                    )
                    .await;
            }
        }
    }

    let mut ping_sent = false;
    let mut ping_deadline =
        tokio::time::Instant::now() + Duration::from_secs(INBOUND_PING_INTERVAL_SECS);
    let mut read_deadline =
        tokio::time::Instant::now() + Duration::from_secs(INBOUND_READ_TIMEOUT_SECS);
    loop {
        if peer.take_disconnect_request() || *shutdown.borrow() {
            break;
        }

        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            _ = &mut evict_rx => {
                return Err("evicted to make room for inbound peer".to_string());
            }
            _ = tokio::time::sleep_until(read_deadline) => {
                return Err("peer read timed out".to_string());
            }
            _ = tokio::time::sleep_until(ping_deadline), if !ping_sent => {
                let nonce: u64 = rand::random();
                send_message_limited(&mut peer, &mut limiter, "ping", &nonce.to_le_bytes()).await?;
                ping_sent = true;
            }
            msg = peer.read_message_counted() => {
                let (command, payload, wire_len) = msg?;
                ping_sent = false;
                ping_deadline =
                    tokio::time::Instant::now() + Duration::from_secs(INBOUND_PING_INTERVAL_SECS);
                read_deadline =
                    tokio::time::Instant::now() + Duration::from_secs(INBOUND_READ_TIMEOUT_SECS);
                limiter.note_recv(wire_len.max(payload.len().saturating_add(24)))?;

                handle_inbound_message(
                    &mut peer,
                    &mut limiter,
                    &mut addr_limiter,
                    &mut misbehavior,
                    &mut verify_budget,
                    &verify_limiter,
                    &verify_semaphore,
                    slot_id,
                    slot_manager.as_ref(),
                    remote_addr,
                    &command,
                    &payload,
                    &chainstate,
                    &params,
                    addr_book.as_ref(),
                    onion_ctx.as_ref(),
                    &mempool,
                    &mempool_policy,
                    &mempool_metrics,
                    &fee_estimator,
                    &flags,
                    &tx_announce,
                    &cfcheckpt_cache,
                    &mut known,
                    &mut requested,
                    &mut peer_fee_filter_per_kb,
                    &mut peer_prefers_headers,
                    &mut peer_wants_cmpct_hb,
                    &mut sent_getaddr,
                    &mut onion_addrs_accepted,
                ).await?;
            }
            announced = announce_rx.recv() => {
                match announced {
                    Ok(txid) => {
                        if known.contains(&txid) {
                            continue;
                        }
                        if should_announce_tx(mempool.as_ref(), &txid, peer_fee_filter_per_kb) {
                            let _ = touch_known(&mut known, txid);
                            send_inv_tx_limited(&mut peer, &mut limiter, &[txid]).await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
            new_block = block_announce_rx.recv() => {
                match new_block {
                    Ok(block_hash) => {
                        announce_block_limited(
                            &mut peer,
                            &mut limiter,
                            chainstate.as_ref(),
                            block_hash,
                            peer_prefers_headers,
                            peer_wants_cmpct_hb,
                        )
                        .await?;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        }
    }

    Ok(())
}

async fn announce_block_limited<S: KeyValueStore>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    chainstate: &ChainState<S>,
    block_hash: Hash256,
    peer_prefers_headers: bool,
    peer_wants_cmpct_hb: bool,
) -> Result<(), String> {
    if peer_wants_cmpct_hb {
        if let Ok(Some(location)) = chainstate.block_location(&block_hash) {
            if let Ok(block_bytes) = chainstate.read_block(location) {
                if let Ok(block) = Block::consensus_decode(&block_bytes) {
                    let nonce: u64 = rand::random();
                    if let Ok(cmpct) = CompactBlock::from_block(&block, nonce) {
                        if let Ok(payload) = build_cmpctblock_payload(&cmpct) {
                            return send_message_limited(peer, limiter, "cmpctblock", &payload)
                                .await;
                        }
                    }
                }
            }
        }
    }
    if peer_prefers_headers {
        if let Ok(Some(header_bytes)) = chainstate.block_header_bytes(&block_hash) {
            let payload = build_headers_payload(&[header_bytes]);
            return send_message_limited(peer, limiter, "headers", &payload).await;
        }
    }
    let payload = build_inv_payload(&[block_hash], MSG_BLOCK);
    send_message_limited(peer, limiter, "inv", &payload).await
}

#[allow(clippy::too_many_arguments)]
async fn handle_inbound_message<S: KeyValueStore + Send + Sync + 'static>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    addr_limiter: &mut InboundAddrRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    verify_budget: &mut PeerVerifyBudget,
    verify_limiter: &Arc<TxVerifyLimiter>,
    verify_semaphore: &Arc<Semaphore>,
    slot_id: u64,
    slot_manager: &InboundSlotManager,
    remote_addr: SocketAddr,
    command: &str,
    payload: &[u8],
    chainstate: &Arc<ChainState<S>>,
    params: &Arc<ChainParams>,
    addr_book: &crate::AddrBook,
    onion_ctx: Option<&InboundOnionContext>,
    mempool: &Arc<Mutex<mempool::Mempool>>,
    mempool_policy: &Arc<mempool::MempoolPolicy>,
    mempool_metrics: &Arc<MempoolMetrics>,
    fee_estimator: &Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: &ValidationFlags,
    tx_announce: &broadcast::Sender<Hash256>,
    cfcheckpt_cache: &Arc<CfCheckptCache>,
    known: &mut HashSet<Hash256>,
    requested: &mut HashSet<Hash256>,
    peer_fee_filter_per_kb: &mut i64,
    peer_prefers_headers: &mut bool,
    peer_wants_cmpct_hb: &mut bool,
    sent_getaddr: &mut bool,
    onion_addrs_accepted: &mut usize,
) -> Result<(), String> {
    match command {
        "ping" => send_message_limited(peer, limiter, "pong", payload).await?,
        "pong" => {}
        "getaddr" => {
            // Rate-limit `getaddr` to once per inbound connection (Bitcoin Core behavior).
            if *sent_getaddr {
                return Ok(());
            }
            *sent_getaddr = true;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_secs() as u32)
                .unwrap_or(0);
            if let Some(ctx) = onion_ctx {
                if peer.wants_addrv2() {
                    let local_ep = ctx.local_onion.as_ref().map(|ep| ep.get());
                    let exclude_self = local_ep.as_ref().map(|ep| ep.pubkey);
                    let mut entries: Vec<([u8; 32], u16)> = Vec::new();
                    if let Some(ep) = local_ep.as_ref() {
                        entries.push((ep.pubkey, ep.port));
                    }
                    let remaining = MAX_INBOUND_ADDR.saturating_sub(entries.len());
                    entries.extend(ctx.onion_book.sample_pubkeys(remaining, exclude_self));
                    let payload = build_tor_v3_addrv2_payload(&entries, peer.local_services(), now);
                    send_message_limited(peer, limiter, "addrv2", &payload).await?;
                    return Ok(());
                }
            }
            let mut sample = addr_book.sample_with_services(MAX_INBOUND_ADDR);
            if sample.len() > MAX_INBOUND_ADDR {
                sample.truncate(MAX_INBOUND_ADDR);
            }
            if peer.wants_addrv2() {
                let payload = build_addrv2_entries_payload(&sample, now);
                send_message_limited(peer, limiter, "addrv2", &payload).await?;
            } else {
                let payload = build_addr_entries_payload(&sample, now);
                send_message_limited(peer, limiter, "addr", &payload).await?;
            }
        }
        "addr" => match parse_addr_with_services(payload) {
            Ok(addrs) => {
                let mut routable: Vec<(SocketAddr, u64)> = addrs
                    .into_iter()
                    .filter(|(addr, _)| crate::is_routable_peer_addr(*addr, params.default_port))
                    .collect();
                let allowed = addr_limiter.allow(routable.len());
                routable.truncate(allowed);
                for &(addr, services) in &routable {
                    if (services & NODE_P2P_V2) != 0 {
                        peer.note_peer_v2_capable(addr);
                    }
                }
                let inserted = addr_book.insert_many_with_services(routable);
                if inserted > 0 {
                    log_debug!(
                        "Addr discovery: learned {} addrs from {} (inbound)",
                        inserted,
                        remote_addr
                    );
                }
            }
            Err(_) => {
                misbehavior.record(20, "malformed addr payload")?;
            }
        },
        "addrv2" => match parse_addrv2_full(payload) {
            Ok(parsed) => {
                let mut routable: Vec<(SocketAddr, u64)> = parsed
                    .clearnet_with_services
                    .into_iter()
                    .filter(|(addr, _)| crate::is_routable_peer_addr(*addr, params.default_port))
                    .collect();
                let allowed = addr_limiter.allow(routable.len());
                routable.truncate(allowed);
                for &(addr, services) in &routable {
                    if (services & NODE_P2P_V2) != 0 {
                        peer.note_peer_v2_capable(addr);
                    }
                }
                let inserted = addr_book.insert_many_with_services(routable);
                if inserted > 0 {
                    log_debug!(
                        "Addr discovery: learned {} addrv2 addrs from {} (inbound)",
                        inserted,
                        remote_addr
                    );
                }
                if let Some(ctx) = onion_ctx {
                    if !parsed.tor_v3.is_empty() {
                        let peer_remaining = crate::tor_control::MAX_ONION_ADDRS_PER_PEER
                            .saturating_sub(*onion_addrs_accepted);
                        if peer_remaining > 0 {
                            let allowed_onion =
                                addr_limiter.allow(parsed.tor_v3.len().min(peer_remaining));
                            if allowed_onion > 0 {
                                let exclude_self =
                                    ctx.local_onion.as_ref().map(|ep| ep.get().pubkey);
                                let inserted_onion = ctx.onion_book.insert_many_addrv2(
                                    &parsed.tor_v3[..allowed_onion],
                                    exclude_self,
                                );
                                *onion_addrs_accepted =
                                    onion_addrs_accepted.saturating_add(inserted_onion);
                                if inserted_onion > 0 {
                                    log_debug!(
                                        "Addr discovery: learned {} .onion v3 peer(s) from {} (inbound)",
                                        inserted_onion,
                                        remote_addr
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Err(_) => {
                misbehavior.record(20, "malformed addrv2 payload")?;
            }
        },
        "getheaders" => {
            handle_getheaders(peer, limiter, misbehavior, chainstate, params, payload).await?
        }
        "sendheaders" => {
            *peer_prefers_headers = true;
        }
        "sendcmpct" => match parse_sendcmpct(payload) {
            Ok((announce, version)) => {
                if version == 1 {
                    *peer_wants_cmpct_hb = announce;
                }
            }
            Err(_) => {
                misbehavior.record(20, "malformed sendcmpct payload")?;
            }
        },
        "getblocktxn" => {
            handle_getblocktxn(peer, limiter, misbehavior, chainstate.as_ref(), payload).await?
        }
        "getcfilters" => {
            handle_getcfilters(peer, limiter, misbehavior, chainstate, payload).await?
        }
        "getcfheaders" => {
            handle_getcfheaders(peer, limiter, misbehavior, chainstate, payload).await?
        }
        "getcfcheckpt" => {
            handle_getcfcheckpt(
                peer,
                limiter,
                misbehavior,
                chainstate,
                cfcheckpt_cache,
                payload,
            )
            .await?
        }
        "inv" => {
            handle_inv(
                peer,
                limiter,
                misbehavior,
                slot_id,
                slot_manager,
                chainstate.as_ref(),
                mempool.as_ref(),
                payload,
                known,
                requested,
            )
            .await?
        }
        "tx" => {
            handle_tx(
                peer,
                limiter,
                misbehavior,
                verify_budget,
                verify_limiter,
                verify_semaphore,
                slot_id,
                slot_manager,
                remote_addr.ip(),
                chainstate,
                params,
                mempool,
                mempool_policy,
                mempool_metrics,
                fee_estimator,
                flags,
                tx_announce,
                known,
                requested,
                payload,
            )
            .await?;
        }
        "mempool" => {
            let txids = mempool_txids(mempool.as_ref(), TX_KNOWN_CAP, *peer_fee_filter_per_kb)?;
            for txid in &txids {
                let _ = touch_known(known, *txid);
            }
            send_inv_tx_limited(peer, limiter, &txids).await?;
        }
        "feefilter" => match parse_feefilter(payload) {
            Ok(filter) => {
                *peer_fee_filter_per_kb = filter;
            }
            Err(_) => {
                misbehavior.record(20, "malformed feefilter payload")?;
            }
        },
        "getdata" => {
            handle_getdata(
                peer,
                limiter,
                misbehavior,
                chainstate.as_ref(),
                mempool.as_ref(),
                payload,
            )
            .await?
        }
        "notfound" => {
            if let Ok(vectors) = parse_inv(payload) {
                for vector in vectors {
                    if vector.inv_type == MSG_TX {
                        let _ = requested.remove(&vector.hash);
                    }
                }
            }
        }
        "reject" => {
            if let Ok(reject) = parse_reject(payload) {
                if reject.message == "tx" {
                    if let Some(txid) = reject.data {
                        let _ = requested.remove(&txid);
                    }
                }
            }
        }
        "version" => {
            misbehavior.record(25, "duplicate post-handshake version")?;
        }
        _ => {}
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_inv<S: KeyValueStore>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    slot_id: u64,
    slot_manager: &InboundSlotManager,
    chainstate: &ChainState<S>,
    mempool: &Mutex<mempool::Mempool>,
    payload: &[u8],
    known: &mut HashSet<Hash256>,
    requested: &mut HashSet<Hash256>,
) -> Result<(), String> {
    let vectors = match parse_inv(payload) {
        Ok(vectors) => vectors,
        Err(_) => {
            misbehavior.record(25, "malformed inv payload")?;
            return Ok(());
        }
    };
    let mut to_request = Vec::new();
    let mut announced_recent_block = false;
    let tip_height = chainstate.best_block().ok().flatten().map(|tip| tip.height);
    {
        let guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        for vector in vectors {
            if vector.inv_type == MSG_BLOCK {
                if !announced_recent_block && touch_known(known, vector.hash) {
                    if let (Some(best_h), Ok(Some(entry))) =
                        (tip_height, chainstate.header_entry(&vector.hash))
                    {
                        if entry.has_block()
                            && !entry.is_failed()
                            && entry.height >= best_h.saturating_sub(12)
                        {
                            announced_recent_block = true;
                        }
                    }
                }
                continue;
            }
            if vector.inv_type != MSG_TX {
                continue;
            }
            let _ = touch_known(known, vector.hash);
            if guard.contains(&vector.hash)
                || guard.has_orphan(&vector.hash)
                || guard.is_recent_reject(&vector.hash)
            {
                continue;
            }
            if requested.len() >= 4_096 {
                requested.clear();
            }
            if requested.insert(vector.hash) {
                to_request.push(vector.hash);
                if to_request.len() >= MAX_INBOUND_TX_REQUEST {
                    break;
                }
            }
        }
    }
    if announced_recent_block {
        slot_manager.note_valid_block(slot_id, Instant::now());
    }
    request_txids_limited(peer, limiter, &to_request).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_tx<S: KeyValueStore + Send + Sync + 'static>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    verify_budget: &mut PeerVerifyBudget,
    verify_limiter: &Arc<TxVerifyLimiter>,
    verify_semaphore: &Arc<Semaphore>,
    slot_id: u64,
    slot_manager: &InboundSlotManager,
    remote_ip: IpAddr,
    chainstate: &Arc<ChainState<S>>,
    params: &Arc<ChainParams>,
    mempool: &Arc<Mutex<mempool::Mempool>>,
    mempool_policy: &Arc<mempool::MempoolPolicy>,
    mempool_metrics: &Arc<MempoolMetrics>,
    fee_estimator: &Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: &ValidationFlags,
    tx_announce: &broadcast::Sender<Hash256>,
    known: &mut HashSet<Hash256>,
    requested: &mut HashSet<Hash256>,
    payload: &[u8],
) -> Result<(), String> {
    let tx = match Transaction::consensus_decode(payload) {
        Ok(tx) => tx,
        Err(_) => {
            misbehavior.record(25, "malformed tx payload")?;
            return Ok(());
        }
    };
    let txid = match tx.txid() {
        Ok(txid) => txid,
        Err(_) => {
            misbehavior.record(25, "invalid txid computation")?;
            return Ok(());
        }
    };
    let raw = payload.to_vec();
    let _ = requested.remove(&txid);

    enum PreVerifyDecision {
        AlreadyPresent,
        RecentReject,
        Conflict,
        Proceed(HashMap<fluxd_primitives::outpoint::OutPoint, mempool::MempoolPrevout>),
    }

    let decision = {
        let mut guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        if guard.contains(&txid) {
            PreVerifyDecision::AlreadyPresent
        } else if guard.is_recent_reject(&txid) {
            PreVerifyDecision::RecentReject
        } else {
            match guard.check_pre_verify_conflicts(&txid, &tx, false) {
                Ok(()) => PreVerifyDecision::Proceed(guard.prevouts_for_tx(&tx)),
                Err(err) => {
                    if err.kind != mempool::MempoolErrorKind::AlreadyInMempool {
                        guard.mark_recent_reject(txid);
                    }
                    if err.kind == mempool::MempoolErrorKind::AlreadyInMempool {
                        PreVerifyDecision::AlreadyPresent
                    } else {
                        PreVerifyDecision::Conflict
                    }
                }
            }
        }
    };

    let mempool_prevouts = match decision {
        PreVerifyDecision::AlreadyPresent => {
            let _ = touch_known(known, txid);
            return Ok(());
        }
        PreVerifyDecision::RecentReject | PreVerifyDecision::Conflict => {
            // State-dependent mempool conflicts and recent-reject repeats are already filtered
            // in O(1) before script/Groth16 work; never score/ban honest peers for them.
            let _ = touch_known(known, txid);
            mempool_metrics.note_relay_reject();
            return Ok(());
        }
        PreVerifyDecision::Proceed(prevouts) => prevouts,
    };

    // Enforce per-connection and cross-connection IP verification work token budgets BEFORE
    // spawning expensive script/Groth16 proof checks.
    let verify_cost = mempool::estimate_tx_verify_cost(&tx, raw.len());
    if !verify_budget.try_consume(verify_cost)
        || !verify_limiter.try_consume(remote_ip, verify_cost)
    {
        mempool_metrics.note_relay_reject();
        return Ok(());
    }

    let Ok(_verify_permit) = Arc::clone(verify_semaphore).acquire_owned().await else {
        return Ok(());
    };

    // Offload script/shielded/UTXO verification onto the blocking pool so slow tx validation
    // cannot stall the Tokio networking runtime.
    let cs_clone = Arc::clone(chainstate);
    let params_clone = Arc::clone(params);
    let policy_clone = Arc::clone(mempool_policy);
    let flags_clone = flags.clone();
    let raw_for_build = raw.clone();
    let build_res = tokio::task::spawn_blocking(move || {
        mempool::build_mempool_entry(
            cs_clone.as_ref(),
            &mempool_prevouts,
            params_clone.as_ref(),
            &flags_clone,
            policy_clone.as_ref(),
            tx,
            raw_for_build,
            true,
        )
    })
    .await
    .map_err(|err| format!("tx validation task failed: {err}"))?;
    drop(_verify_permit);

    let entry = match build_res {
        Ok(entry) => entry,
        Err(err) => {
            if err.kind == mempool::MempoolErrorKind::MissingInput {
                if let Ok(mut guard) = mempool.lock() {
                    guard.store_orphan(txid, raw, err.missing_inputs.clone(), true);
                }
                let _ = touch_known(known, txid);

                let mut parent_txids: Vec<Hash256> = err
                    .missing_inputs
                    .into_iter()
                    .map(|outpoint| outpoint.hash)
                    .collect();
                parent_txids.sort();
                parent_txids.dedup();
                parent_txids.retain(|hash| *hash != [0u8; 32]);
                let mut to_request = Vec::new();
                for parent in parent_txids {
                    if requested.len() >= 4_096 {
                        requested.clear();
                    }
                    if requested.insert(parent) {
                        to_request.push(parent);
                        if to_request.len() >= MAX_INBOUND_TX_REQUEST {
                            break;
                        }
                    }
                }
                if !to_request.is_empty() {
                    request_txids_limited(peer, limiter, &to_request).await?;
                }
                return Ok(());
            }
            if err.kind == mempool::MempoolErrorKind::Internal {
                log_warn!(
                    "mempool reject {}: {}",
                    crate::stats::hash256_to_hex(&txid),
                    err
                );
            } else {
                if let Ok(mut guard) = mempool.lock() {
                    guard.mark_recent_reject(txid);
                }
                if matches!(
                    err.kind,
                    mempool::MempoolErrorKind::InvalidScript
                        | mempool::MempoolErrorKind::InvalidShielded
                ) {
                    misbehavior.record(10, "invalid transaction script/shielded proof")?;
                }
            }
            let _ = touch_known(known, txid);
            mempool_metrics.note_relay_reject();
            return Ok(());
        }
    };

    let current_estimate = crate::current_fee_estimate(chainstate.as_ref());
    let tx_info = crate::fee_estimator::MempoolTxInfo {
        txid,
        height: u32::try_from(entry.height.max(0)).unwrap_or(0),
        fee: entry.fee,
        size: entry.size(),
        starting_priority: entry.starting_priority(),
        was_clear_at_entry: entry.was_clear_at_entry,
    };
    let insert_result = {
        let mut guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        if guard.contains(&txid) {
            return Ok(());
        }
        if !entry.parents.iter().all(|parent| guard.contains(parent)) {
            let missing_inputs: Vec<fluxd_primitives::outpoint::OutPoint> = entry
                .spent_outpoints
                .iter()
                .filter(|outpoint| {
                    entry.parents.contains(&outpoint.hash) && !guard.contains(&outpoint.hash)
                })
                .cloned()
                .collect();
            if !missing_inputs.is_empty() {
                guard.store_orphan(txid, raw, missing_inputs, true);
            }
            let _ = touch_known(known, txid);
            return Ok(());
        }
        match guard.insert(entry) {
            Ok(outcome) => {
                mempool_metrics.note_relay_accept();
                if outcome.evicted > 0 {
                    mempool_metrics.note_evicted(outcome.evicted, outcome.evicted_bytes);
                }
                Ok(outcome.evicted_txids)
            }
            Err(err) => {
                if err.kind == mempool::MempoolErrorKind::Internal {
                    log_warn!(
                        "mempool insert failed {}: {}",
                        crate::stats::hash256_to_hex(&txid),
                        err
                    );
                } else if err.kind != mempool::MempoolErrorKind::AlreadyInMempool {
                    guard.mark_recent_reject(txid);
                }
                mempool_metrics.note_relay_reject();
                Err(err.kind)
            }
        }
    };
    let evicted_txids = match insert_result {
        Ok(evicted_txids) => evicted_txids,
        Err(_kind) => {
            // Never DoS-score state-dependent insert conflicts; pre-verify already keeps them cheap.
            return Ok(());
        }
    };
    slot_manager.note_valid_tx(slot_id, Instant::now());
    if let Ok(mut estimator) = fee_estimator.lock() {
        estimator.process_transaction(tx_info, current_estimate);
        for txid in evicted_txids {
            estimator.remove_transaction(&txid);
        }
    }

    let _ = touch_known(known, txid);
    let _ = tx_announce.send(txid);

    let cs_clone = Arc::clone(chainstate);
    let params_clone = Arc::clone(params);
    let mempool_clone = Arc::clone(mempool);
    let policy_clone = Arc::clone(mempool_policy);
    let flags_clone = flags.clone();
    let orphan_outcome = tokio::task::spawn_blocking(move || {
        mempool::process_orphans_after_accept(
            cs_clone.as_ref(),
            params_clone.as_ref(),
            mempool_clone.as_ref(),
            policy_clone.as_ref(),
            &flags_clone,
            txid,
        )
    })
    .await
    .map_err(|err| format!("orphan validation task failed: {err}"))?;
    if orphan_outcome.evicted > 0 {
        mempool_metrics.note_evicted(orphan_outcome.evicted, orphan_outcome.evicted_bytes);
    }
    if let Ok(mut estimator) = fee_estimator.lock() {
        for txid in orphan_outcome.evicted_txids {
            estimator.remove_transaction(&txid);
        }
        for accepted in &orphan_outcome.accepted {
            estimator.process_transaction(
                crate::fee_estimator::MempoolTxInfo {
                    txid: accepted.txid,
                    height: accepted.height,
                    fee: accepted.fee,
                    size: accepted.size,
                    starting_priority: accepted.starting_priority,
                    was_clear_at_entry: accepted.was_clear_at_entry,
                },
                current_estimate,
            );
        }
    }
    for accepted in orphan_outcome.accepted {
        mempool_metrics.note_relay_accept();
        let _ = tx_announce.send(accepted.txid);
    }
    Ok(())
}

async fn handle_getheaders<S: KeyValueStore + Send + Sync + 'static>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    chainstate: &Arc<ChainState<S>>,
    params: &Arc<ChainParams>,
    payload: &[u8],
) -> Result<(), String> {
    let request = match parse_getheaders(payload) {
        Ok(request) => request,
        Err(_) => {
            misbehavior.record(25, "malformed getheaders payload")?;
            return Ok(());
        }
    };
    let remote_version = peer.remote_version();
    let cs_clone = Arc::clone(chainstate);
    let params_clone = Arc::clone(params);
    let (resp_cmd, resp_payload) =
        tokio::task::spawn_blocking(move || -> Result<(&'static str, Vec<u8>), String> {
            let chainstate = cs_clone.as_ref();
            let params = params_clone.as_ref();
            let (tip_hash, tip_height) =
                match chainstate.best_header().map_err(|err| err.to_string())? {
                    Some(tip) => (tip.hash, tip.height),
                    None => (params.consensus.hash_genesis_block, 0),
                };

            let mut anchor_height = 0i32;
            for candidate in request.locator {
                let Some(entry) = chainstate
                    .header_entry(&candidate)
                    .map_err(|err| err.to_string())?
                else {
                    continue;
                };
                if entry.height < 0 || entry.height > tip_height {
                    continue;
                }
                let Some(ancestor) = chainstate
                    .header_ancestor_hash(&tip_hash, entry.height)
                    .map_err(|err| err.to_string())?
                else {
                    continue;
                };
                if ancestor == candidate {
                    anchor_height = entry.height;
                    break;
                }
            }

            let start_height = anchor_height.saturating_add(1);
            if start_height > tip_height {
                return Ok(("headers", build_headers_payload(&[])));
            }

            let latest_checkpoint = ChainState::<S>::latest_checkpoint_height(&params.consensus);
            let use_compact_headers =
                remote_version >= CMPHEADERS_VERSION && start_height < latest_checkpoint;

            let max_count = if use_compact_headers {
                MAX_CMPHEADERS_RESULTS as i32
            } else {
                160
            };
            let mut end_height = start_height
                .saturating_add(max_count)
                .saturating_sub(1)
                .min(tip_height);
            if use_compact_headers {
                end_height = end_height.min(latest_checkpoint.saturating_sub(1));
            }
            if request.stop != [0u8; 32] {
                if let Some(stop_entry) = chainstate
                    .header_entry(&request.stop)
                    .map_err(|err| err.to_string())?
                {
                    if stop_entry.height >= start_height && stop_entry.height <= tip_height {
                        if let Some(ancestor) = chainstate
                            .header_ancestor_hash(&tip_hash, stop_entry.height)
                            .map_err(|err| err.to_string())?
                        {
                            if ancestor == request.stop {
                                end_height = end_height.min(stop_entry.height);
                            }
                        }
                    }
                }
            }

            if use_compact_headers {
                let mut compact_headers = Vec::new();
                for height in start_height..=end_height {
                    let Some(hash) = chainstate
                        .header_ancestor_hash(&tip_hash, height)
                        .map_err(|err| err.to_string())?
                    else {
                        break;
                    };
                    let Some(bytes) = chainstate
                        .block_header_bytes(&hash)
                        .map_err(|err| err.to_string())?
                    else {
                        break;
                    };
                    let Ok(header) = BlockHeader::consensus_decode(&bytes) else {
                        break;
                    };
                    compact_headers.push(CompactBlockHeader::from_header(header));
                }
                return Ok(("cmpheaders", build_cmpheaders_payload(&compact_headers)));
            }

            let mut headers: Vec<Vec<u8>> = Vec::new();
            for height in start_height..=end_height {
                let hash = match chainstate
                    .header_ancestor_hash(&tip_hash, height)
                    .map_err(|err| err.to_string())?
                {
                    Some(hash) => hash,
                    None => break,
                };
                let bytes = match chainstate
                    .block_header_bytes(&hash)
                    .map_err(|err| err.to_string())?
                {
                    Some(bytes) => bytes,
                    None => break,
                };
                headers.push(bytes);
            }

            Ok(("headers", build_headers_payload(&headers)))
        })
        .await
        .map_err(|err| format!("getheaders task failed: {err}"))??;

    send_message_limited(peer, limiter, resp_cmd, &resp_payload).await?;
    Ok(())
}

async fn handle_getdata<S: KeyValueStore>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    chainstate: &ChainState<S>,
    mempool: &Mutex<mempool::Mempool>,
    payload: &[u8],
) -> Result<(), String> {
    let invs = match parse_inv(payload) {
        Ok(invs) => invs,
        Err(_) => {
            misbehavior.record(25, "malformed getdata payload")?;
            return Ok(());
        }
    };
    let mut missing_blocks: Vec<Hash256> = Vec::new();
    let mut missing_txs: Vec<Hash256> = Vec::new();
    for inv in invs.into_iter().take(MAX_INBOUND_GETDATA) {
        match inv.inv_type {
            MSG_BLOCK | MSG_CMPCT_BLOCK => {
                let location = match chainstate
                    .block_location(&inv.hash)
                    .map_err(|err| err.to_string())?
                {
                    Some(location) => location,
                    None => {
                        missing_blocks.push(inv.hash);
                        continue;
                    }
                };
                let block_bytes = match chainstate.read_block(location) {
                    Ok(bytes) => bytes,
                    Err(fluxd_chainstate::state::ChainStateError::FlatFile(
                        fluxd_chainstate::flatfiles::FlatFileError::Io(err),
                    )) if err.kind() == std::io::ErrorKind::NotFound => {
                        missing_blocks.push(inv.hash);
                        continue;
                    }
                    Err(err) => return Err(err.to_string()),
                };
                if inv.inv_type == MSG_CMPCT_BLOCK {
                    let tip_height = chainstate
                        .best_block()
                        .ok()
                        .flatten()
                        .map(|t| t.height)
                        .unwrap_or(0);
                    let block_height = chainstate
                        .header_entry(&inv.hash)
                        .ok()
                        .flatten()
                        .map(|e| e.height)
                        .unwrap_or(-1);
                    let within_depth = block_height >= 0
                        && tip_height.saturating_sub(block_height) <= MAX_CMPCTBLOCK_DEPTH;
                    if within_depth {
                        if let Ok(block) = Block::consensus_decode(&block_bytes) {
                            let nonce: u64 = rand::random();
                            if let Ok(cmpct) = CompactBlock::from_block(&block, nonce) {
                                if let Ok(payload) = build_cmpctblock_payload(&cmpct) {
                                    send_message_limited(peer, limiter, "cmpctblock", &payload)
                                        .await?;
                                    continue;
                                }
                            }
                        }
                    }
                }
                send_message_limited(peer, limiter, "block", &block_bytes).await?;
            }
            MSG_TX => {
                let raw = {
                    let guard = mempool
                        .lock()
                        .map_err(|_| "mempool lock poisoned".to_string())?;
                    guard.get(&inv.hash).map(|entry| entry.raw.clone())
                };
                if let Some(raw) = raw {
                    send_message_limited(peer, limiter, "tx", &raw).await?;
                } else {
                    missing_txs.push(inv.hash);
                }
            }
            _ => {}
        }
    }

    if !missing_blocks.is_empty() {
        let payload = build_inv_payload(&missing_blocks, MSG_BLOCK);
        send_message_limited(peer, limiter, "notfound", &payload).await?;
    }
    if !missing_txs.is_empty() {
        let payload = build_inv_payload(&missing_txs, MSG_TX);
        send_message_limited(peer, limiter, "notfound", &payload).await?;
    }
    Ok(())
}

async fn handle_getblocktxn<S: KeyValueStore>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    chainstate: &ChainState<S>,
    payload: &[u8],
) -> Result<(), String> {
    const MAX_GETBLOCKTXN_DEPTH: i32 = 15;
    let req = match parse_getblocktxn(payload) {
        Ok(req) => req,
        Err(_) => {
            misbehavior.record(25, "malformed getblocktxn payload")?;
            return Ok(());
        }
    };
    let Some(entry) = chainstate
        .header_entry(&req.block_hash)
        .map_err(|err| err.to_string())?
    else {
        return Ok(());
    };
    let tip_height = chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .map(|t| t.height)
        .unwrap_or(-1);
    if tip_height.saturating_sub(entry.height) > MAX_GETBLOCKTXN_DEPTH {
        return Ok(());
    }
    let Some(loc) = chainstate
        .block_location(&req.block_hash)
        .map_err(|err| err.to_string())?
    else {
        return Ok(());
    };
    let Ok(block_bytes) = chainstate.read_block(loc) else {
        return Ok(());
    };
    let Ok(block) = Block::consensus_decode(&block_bytes) else {
        return Ok(());
    };
    let mut txn = Vec::with_capacity(req.indexes.len());
    for &idx in &req.indexes {
        let Some(tx) = block.transactions.get(idx as usize) else {
            misbehavior.record(50, "getblocktxn index out of bounds")?;
            return Ok(());
        };
        txn.push(tx.clone());
    }
    let resp = BlockTransactions {
        block_hash: req.block_hash,
        txn,
    };
    let payload = build_blocktxn_payload(&resp)?;
    send_message_limited(peer, limiter, "blocktxn", &payload).await
}

enum Bip157Lookup<T> {
    Ready(T),
    Ignore,
    Misbehavior(u32, &'static str),
}

async fn handle_getcfilters<S: KeyValueStore + Send + Sync + 'static>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    chainstate: &Arc<ChainState<S>>,
    payload: &[u8],
) -> Result<(), String> {
    if !chainstate.index_ready(SecondaryIndex::BlockFilter) {
        return Ok(());
    }
    let req = match parse_getcfilters(payload) {
        Ok(req) => req,
        Err(_) => {
            misbehavior.record(20, "malformed getcfilters payload")?;
            return Ok(());
        }
    };
    if req.filter_type != BIP157_FILTER_TYPE_BASIC {
        return Ok(());
    }
    let cs = Arc::clone(chainstate);
    let lookup =
        tokio::task::spawn_blocking(move || -> Result<Bip157Lookup<Vec<CFilter>>, String> {
            let Some(best_block) = cs.best_block().map_err(|err| err.to_string())? else {
                return Ok(Bip157Lookup::Ignore);
            };
            let Some(stop_entry) = cs
                .header_entry(&req.stop_hash)
                .map_err(|err| err.to_string())?
            else {
                return Ok(Bip157Lookup::Ignore);
            };
            if stop_entry.height < 0 || stop_entry.height > best_block.height {
                return Ok(Bip157Lookup::Ignore);
            }
            if cs
                .height_hash(stop_entry.height)
                .map_err(|err| err.to_string())?
                != Some(req.stop_hash)
            {
                return Ok(Bip157Lookup::Ignore);
            }
            let stop_height = stop_entry.height as u32;
            if req.start_height > stop_height {
                return Ok(Bip157Lookup::Misbehavior(
                    20,
                    "getcfilters start_height exceeds stop_height",
                ));
            }
            let count = (stop_height - req.start_height).saturating_add(1);
            if count > BIP157_MAX_CFILTERS_RANGE {
                return Ok(Bip157Lookup::Misbehavior(
                    20,
                    "getcfilters range exceeds BIP 157 limit",
                ));
            }

            let mut filters = Vec::with_capacity(count as usize);
            let mut total_bytes = 0usize;
            for height in req.start_height..=stop_height {
                let Some(block_hash) = cs
                    .height_hash(height as i32)
                    .map_err(|err| err.to_string())?
                else {
                    return Ok(Bip157Lookup::Ignore);
                };
                let Some((filter_bytes, _, _)) = cs
                    .block_filter(&block_hash)
                    .map_err(|err| err.to_string())?
                else {
                    return Ok(Bip157Lookup::Ignore);
                };
                total_bytes = total_bytes.saturating_add(filter_bytes.len().saturating_add(64));
                if total_bytes > INBOUND_MAX_BYTES_SENT_PER_WINDOW {
                    return Ok(Bip157Lookup::Ignore);
                }
                filters.push(CFilter {
                    filter_type: BIP157_FILTER_TYPE_BASIC,
                    block_hash,
                    filter: filter_bytes,
                });
            }
            if cs
                .height_hash(stop_entry.height)
                .map_err(|err| err.to_string())?
                != Some(req.stop_hash)
            {
                return Ok(Bip157Lookup::Ignore);
            }
            Ok(Bip157Lookup::Ready(filters))
        })
        .await
        .map_err(|err| format!("getcfilters task failed: {err}"))??;

    match lookup {
        Bip157Lookup::Ready(filters) => {
            for filter in filters {
                let encoded = build_cfilter_payload(&filter);
                send_message_limited(peer, limiter, "cfilter", &encoded).await?;
            }
        }
        Bip157Lookup::Ignore => {}
        Bip157Lookup::Misbehavior(points, reason) => {
            misbehavior.record(points, reason)?;
        }
    }
    Ok(())
}

async fn handle_getcfheaders<S: KeyValueStore + Send + Sync + 'static>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    chainstate: &Arc<ChainState<S>>,
    payload: &[u8],
) -> Result<(), String> {
    if !chainstate.index_ready(SecondaryIndex::BlockFilter) {
        return Ok(());
    }
    let req = match parse_getcfheaders(payload) {
        Ok(req) => req,
        Err(_) => {
            misbehavior.record(20, "malformed getcfheaders payload")?;
            return Ok(());
        }
    };
    if req.filter_type != BIP157_FILTER_TYPE_BASIC {
        return Ok(());
    }
    let cs = Arc::clone(chainstate);
    let lookup = tokio::task::spawn_blocking(move || -> Result<Bip157Lookup<CFHeaders>, String> {
        let Some(best_block) = cs.best_block().map_err(|err| err.to_string())? else {
            return Ok(Bip157Lookup::Ignore);
        };
        let Some(stop_entry) = cs
            .header_entry(&req.stop_hash)
            .map_err(|err| err.to_string())?
        else {
            return Ok(Bip157Lookup::Ignore);
        };
        if stop_entry.height < 0 || stop_entry.height > best_block.height {
            return Ok(Bip157Lookup::Ignore);
        }
        if cs
            .height_hash(stop_entry.height)
            .map_err(|err| err.to_string())?
            != Some(req.stop_hash)
        {
            return Ok(Bip157Lookup::Ignore);
        }
        let stop_height = stop_entry.height as u32;
        if req.start_height > stop_height {
            return Ok(Bip157Lookup::Misbehavior(
                20,
                "getcfheaders start_height exceeds stop_height",
            ));
        }
        let count = (stop_height - req.start_height).saturating_add(1);
        if count > BIP157_MAX_CFHEADERS_RANGE {
            return Ok(Bip157Lookup::Misbehavior(
                20,
                "getcfheaders range exceeds BIP 157 limit",
            ));
        }

        let prev_filter_header = if req.start_height == 0 {
            [0u8; 32]
        } else {
            let Some(prev_hash) = cs
                .height_hash((req.start_height - 1) as i32)
                .map_err(|err| err.to_string())?
            else {
                return Ok(Bip157Lookup::Ignore);
            };
            let Some((_, prev_header)) = cs
                .block_filter_header(&prev_hash)
                .map_err(|err| err.to_string())?
            else {
                return Ok(Bip157Lookup::Ignore);
            };
            prev_header
        };

        let mut filter_hashes = Vec::with_capacity(count as usize);
        let mut running_header = prev_filter_header;
        for height in req.start_height..=stop_height {
            let Some(block_hash) = cs
                .height_hash(height as i32)
                .map_err(|err| err.to_string())?
            else {
                return Ok(Bip157Lookup::Ignore);
            };
            let Some((filter_hash, stored_header)) = cs
                .block_filter_header(&block_hash)
                .map_err(|err| err.to_string())?
            else {
                return Ok(Bip157Lookup::Ignore);
            };
            let expected =
                fluxd_chainstate::gcs_filter::compute_filter_header(&filter_hash, &running_header);
            if expected != stored_header {
                return Ok(Bip157Lookup::Ignore);
            }
            running_header = stored_header;
            filter_hashes.push(filter_hash);
        }
        if cs
            .height_hash(stop_entry.height)
            .map_err(|err| err.to_string())?
            != Some(req.stop_hash)
        {
            return Ok(Bip157Lookup::Ignore);
        }
        Ok(Bip157Lookup::Ready(CFHeaders {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: req.stop_hash,
            prev_filter_header,
            filter_hashes,
        }))
    })
    .await
    .map_err(|err| format!("getcfheaders task failed: {err}"))??;

    match lookup {
        Bip157Lookup::Ready(resp) => {
            let encoded = build_cfheaders_payload(&resp);
            send_message_limited(peer, limiter, "cfheaders", &encoded).await?;
        }
        Bip157Lookup::Ignore => {}
        Bip157Lookup::Misbehavior(points, reason) => {
            misbehavior.record(points, reason)?;
        }
    }
    Ok(())
}

async fn handle_getcfcheckpt<S: KeyValueStore + Send + Sync + 'static>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    chainstate: &Arc<ChainState<S>>,
    cfcheckpt_cache: &Arc<CfCheckptCache>,
    payload: &[u8],
) -> Result<(), String> {
    if !chainstate.index_ready(SecondaryIndex::BlockFilter) {
        return Ok(());
    }
    let req = match parse_getcfcheckpt(payload) {
        Ok(req) => req,
        Err(_) => {
            misbehavior.record(20, "malformed getcfcheckpt payload")?;
            return Ok(());
        }
    };
    if req.filter_type != BIP157_FILTER_TYPE_BASIC {
        return Ok(());
    }
    let cs = Arc::clone(chainstate);
    let cache = Arc::clone(cfcheckpt_cache);
    let lookup = tokio::task::spawn_blocking(move || -> Result<Bip157Lookup<CFCheckpt>, String> {
        let Some(best_block) = cs.best_block().map_err(|err| err.to_string())? else {
            return Ok(Bip157Lookup::Ignore);
        };
        if let Some(cached_headers) = cache.get(req.filter_type, req.stop_hash, best_block.hash) {
            return Ok(Bip157Lookup::Ready(CFCheckpt {
                filter_type: BIP157_FILTER_TYPE_BASIC,
                stop_hash: req.stop_hash,
                filter_headers: (*cached_headers).clone(),
            }));
        }
        let Some(stop_entry) = cs
            .header_entry(&req.stop_hash)
            .map_err(|err| err.to_string())?
        else {
            return Ok(Bip157Lookup::Ignore);
        };
        if stop_entry.height < 0 || stop_entry.height > best_block.height {
            return Ok(Bip157Lookup::Ignore);
        }
        if cs
            .height_hash(stop_entry.height)
            .map_err(|err| err.to_string())?
            != Some(req.stop_hash)
        {
            return Ok(Bip157Lookup::Ignore);
        }
        if cs
            .block_filter_header(&req.stop_hash)
            .map_err(|err| err.to_string())?
            .is_none()
        {
            return Ok(Bip157Lookup::Ignore);
        }
        let stop_height = stop_entry.height as u32;
        let num_checkpts = (stop_height / BIP157_CFCHECKPT_INTERVAL) as usize;
        let mut filter_headers = Vec::with_capacity(num_checkpts);
        for idx in 1..=num_checkpts {
            let height = (idx as u32).saturating_mul(BIP157_CFCHECKPT_INTERVAL);
            let Some(block_hash) = cs
                .height_hash(height as i32)
                .map_err(|err| err.to_string())?
            else {
                return Ok(Bip157Lookup::Ignore);
            };
            let Some((_, header)) = cs
                .block_filter_header(&block_hash)
                .map_err(|err| err.to_string())?
            else {
                return Ok(Bip157Lookup::Ignore);
            };
            filter_headers.push(header);
        }
        if cs
            .height_hash(stop_entry.height)
            .map_err(|err| err.to_string())?
            != Some(req.stop_hash)
        {
            return Ok(Bip157Lookup::Ignore);
        }
        if cs
            .best_block()
            .map_err(|err| err.to_string())?
            .is_some_and(|tip| tip.hash == best_block.hash)
        {
            cache.insert(
                req.filter_type,
                req.stop_hash,
                best_block.hash,
                Arc::new(filter_headers.clone()),
            );
        }
        Ok(Bip157Lookup::Ready(CFCheckpt {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: req.stop_hash,
            filter_headers,
        }))
    })
    .await
    .map_err(|err| format!("getcfcheckpt task failed: {err}"))??;

    match lookup {
        Bip157Lookup::Ready(resp) => {
            let encoded = build_cfcheckpt_payload(&resp);
            send_message_limited(peer, limiter, "cfcheckpt", &encoded).await?;
        }
        Bip157Lookup::Ignore => {}
        Bip157Lookup::Misbehavior(points, reason) => {
            misbehavior.record(points, reason)?;
        }
    }
    Ok(())
}

pub(crate) async fn request_txids_limited(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    txids: &[Hash256],
) -> Result<(), String> {
    for chunk in txids.chunks(TX_GETDATA_BATCH) {
        let payload = build_inv_payload(chunk, MSG_TX);
        send_message_limited(peer, limiter, "getdata", &payload).await?;
    }
    Ok(())
}

fn should_announce_tx(
    mempool: &Mutex<mempool::Mempool>,
    txid: &Hash256,
    peer_fee_filter_per_kb: i64,
) -> bool {
    let peer_fee_filter_per_kb = peer_fee_filter_per_kb.max(0);
    let guard = match mempool.lock() {
        Ok(guard) => guard,
        Err(_) => return false,
    };
    let entry = match guard.get(txid) {
        Some(entry) => entry,
        None => return false,
    };
    if peer_fee_filter_per_kb == 0 {
        return true;
    }
    fee_rate_per_kb(entry.fee, entry.size()) >= peer_fee_filter_per_kb
}

fn mempool_txids(
    mempool: &Mutex<mempool::Mempool>,
    limit: usize,
    peer_fee_filter_per_kb: i64,
) -> Result<Vec<Hash256>, String> {
    let guard = mempool
        .lock()
        .map_err(|_| "mempool lock poisoned".to_string())?;
    let peer_fee_filter_per_kb = peer_fee_filter_per_kb.max(0);
    let mut out = Vec::new();
    for entry in guard.entries() {
        if out.len() >= limit {
            break;
        }
        if peer_fee_filter_per_kb > 0
            && fee_rate_per_kb(entry.fee, entry.size()) < peer_fee_filter_per_kb
        {
            continue;
        }
        out.push(entry.txid);
    }
    Ok(out)
}

fn touch_known(known: &mut HashSet<Hash256>, txid: Hash256) -> bool {
    if known.len() >= TX_KNOWN_CAP {
        known.clear();
    }
    known.insert(txid)
}

fn fee_rate_per_kb(fee: i64, size: usize) -> i64 {
    let size = i64::try_from(size.max(1)).unwrap_or(i64::MAX);
    fee.saturating_mul(1000).saturating_div(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inbound_slot_manager_enforces_ip_netgroup_and_loopback_caps() {
        let now = Instant::now();
        let manager = InboundSlotManager::new(125, MAX_INBOUND_LOOPBACK);
        let ip1: SocketAddr = "198.51.100.7:40000".parse().unwrap();
        let ip2: SocketAddr = "198.51.100.8:40000".parse().unwrap();
        let ip3: SocketAddr = "198.51.200.9:40000".parse().unwrap();

        // Single IPv4 capped at MAX_INBOUND_PER_IP (4).
        let mut permits = Vec::new();
        for _ in 0..MAX_INBOUND_PER_IP {
            permits.push(
                manager
                    .try_admit(ip1, now)
                    .expect("within per-IP cap")
                    .permit,
            );
        }
        assert!(manager.try_admit(ip1, now).is_err());

        // Second IP in the same /16 fills the remaining MAX_INBOUND_PER_NETGROUP (8) slots.
        for _ in 0..(MAX_INBOUND_PER_NETGROUP - MAX_INBOUND_PER_IP) {
            permits.push(
                manager
                    .try_admit(ip2, now)
                    .expect("within /16 netgroup cap")
                    .permit,
            );
        }
        // Third IP in the same 198.51.0.0/16 netgroup must be refused.
        assert!(manager.try_admit(ip3, now).is_err());

        // Dropping one slot immediately restores admission for the netgroup.
        permits.pop();
        permits.push(
            manager
                .try_admit(ip3, now)
                .expect("slot freed in /16 netgroup")
                .permit,
        );

        // IPv6 /64 netgroup is likewise capped at MAX_INBOUND_PER_NETGROUP.
        let mut v6_permits = Vec::new();
        for host in 1u16..=(MAX_INBOUND_PER_NETGROUP as u16) {
            let addr: SocketAddr = format!("[2001:db8:abcd:1234::{host}]:40000")
                .parse()
                .unwrap();
            v6_permits.push(manager.try_admit(addr, now).expect("within /64 cap").permit);
        }
        let v6_extra: SocketAddr = "[2001:db8:abcd:1234::999]:40000".parse().unwrap();
        assert!(manager.try_admit(v6_extra, now).is_err());

        // Loopback (v4, v6, and ::ffff:127.0.0.1) shares a dedicated bounded Tor loopback cap.
        let loop_manager = InboundSlotManager::new(125, MAX_INBOUND_LOOPBACK);
        let mut loop_permits = Vec::new();
        let loop_addrs: [SocketAddr; 3] = [
            "127.0.0.1:41000".parse().unwrap(),
            "[::1]:41001".parse().unwrap(),
            "[::ffff:127.0.0.1]:41002".parse().unwrap(),
        ];
        for i in 0..MAX_INBOUND_LOOPBACK {
            loop_permits.push(
                loop_manager
                    .try_admit(loop_addrs[i % 3], now)
                    .expect("within bounded loopback cap")
                    .permit,
            );
        }
        assert!(loop_manager.try_admit(loop_addrs[0], now).is_err());
        assert!(loop_manager.try_admit(loop_addrs[2], now).is_err());
    }

    #[test]
    fn inbound_misbehavior_decays_over_time_and_bans_at_threshold() {
        let book = Arc::new(crate::peer_book::HeaderPeerBook::default());
        let ip: IpAddr = "203.0.113.42".parse().unwrap();
        let mut misbehavior = InboundMisbehavior::new(ip, Arc::clone(&book));
        let start = Instant::now();
        misbehavior.last_decay = start;

        // Accumulate 90 points without banning.
        misbehavior.record_at(50, "test", start).unwrap();
        misbehavior
            .record_at(40, "test", start + Duration::from_secs(60))
            .unwrap();
        assert_eq!(misbehavior.score, 90);
        assert!(!book.is_ip_banned(ip));

        // After 10 minutes (2 intervals), score decays by 20 (90 -> 70), so +20 reaches 90 (no ban).
        misbehavior
            .record_at(20, "test", start + Duration::from_secs(600))
            .unwrap();
        assert_eq!(misbehavior.score, 90);
        assert!(!book.is_ip_banned(ip));

        // Another +20 right away reaches 110 >= 100 and bans the IP.
        let err = misbehavior
            .record_at(20, "burst", start + Duration::from_secs(605))
            .expect_err("must ban at threshold");
        assert!(err.contains("banned"));
        assert!(book.is_ip_banned(ip));
    }

    #[test]
    fn loopback_inbound_misbehavior_disconnects_without_ip_ban() {
        let book = Arc::new(crate::peer_book::HeaderPeerBook::default());
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let mut misbehavior = InboundMisbehavior::new(loopback, Arc::clone(&book));
        let now = Instant::now();
        let err = misbehavior
            .record_at(120, "tor hidden service abuse", now)
            .expect_err("loopback misbehaving peer must still disconnect");
        assert!(err.contains("disconnected"));
        assert!(
            !book.is_ip_banned(loopback),
            "loopback proxy/Tor endpoint must never be IP-banned"
        );

        // Dual-stack IPv4-mapped loopback (`::ffff:127.0.0.1`) must also never be IP-banned
        // and must be exempt from per-IP connection limits.
        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let mut mapped_misbehavior = InboundMisbehavior::new(mapped_loopback, Arc::clone(&book));
        let err = mapped_misbehavior
            .record_at(120, "dual-stack tor hidden service abuse", now)
            .expect_err("IPv4-mapped loopback peer must still disconnect");
        assert!(err.contains("disconnected"));
        assert!(!book.is_ip_banned(loopback));
        assert!(!book.is_ip_banned(mapped_loopback));

        let manager = InboundSlotManager::new(125, MAX_INBOUND_LOOPBACK);
        let mapped_addr: SocketAddr = "[::ffff:127.0.0.1]:42000".parse().unwrap();
        let mut mapped_permits = Vec::new();
        for _ in 0..(MAX_INBOUND_PER_IP + 4) {
            mapped_permits.push(
                manager
                    .try_admit(mapped_addr, now)
                    .expect("IPv4-mapped loopback uses dedicated loopback cap beyond per-IP cap")
                    .permit,
            );
        }
        assert_eq!(manager.active_count(), MAX_INBOUND_PER_IP + 4);
    }

    #[test]
    fn inbound_addr_rate_limiter_enforces_token_bucket() {
        let start = Instant::now();
        let mut limiter = InboundAddrRateLimiter::new_at(start);
        assert_eq!(limiter.allow_at(600, start), 600);
        assert_eq!(limiter.allow_at(600, start), 400);
        assert_eq!(limiter.allow_at(100, start), 0);
        // After 50s at 0.1 addr/s, 5 tokens refill.
        assert_eq!(limiter.allow_at(20, start + Duration::from_secs(50)), 5);
        assert_eq!(limiter.allow_at(20, start + Duration::from_secs(50)), 0);
    }

    #[tokio::test]
    async fn loopback_p2p_sendaddrv2_exchanges_tor_v3_onions_without_clearnet_leak() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_consensus::params::{chain_params, Network};
        use fluxd_storage::memory::MemoryStore;

        let tmp_path = std::env::temp_dir().join(format!(
            "fluxd-p2p-server-onion-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_path);
        std::fs::create_dir_all(&tmp_path).expect("create tempdir");
        let blocks = FlatFileStore::new(tmp_path.join("blocks"), 1024 * 1024).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(tmp_path.join("blocks"), "undo", 1024 * 1024)
            .expect("undo");
        let store = Arc::new(MemoryStore::new());
        let chainstate = Arc::new(ChainState::new(store, blocks, undo));
        let params = Arc::new(chain_params(Network::Regtest));
        let addr_book = Arc::new(crate::AddrBook::default());
        let onion_book = Arc::new(crate::tor_control::OnionAddrBook::default());

        let local_pk = [0x11u8; 32];
        let known_pk = [0x22u8; 32];
        let incoming_pk = [0x33u8; 32];
        let local_service_id = crate::tor_control::tor_v3_pubkey_to_service_id(&local_pk);
        let local_onion =
            crate::tor_control::LocalOnionEndpoint::from_service_id(local_service_id, 16125)
                .expect("local onion");
        assert!(onion_book.insert_pubkey(known_pk, 16125, crate::p2p::NODE_NETWORK, 1_700_000_000));

        let listener = bind_inbound_p2p("127.0.0.1:0".parse().unwrap())
            .await
            .expect("bind loopback");
        let bound_addr = listener.local_addr().expect("bound addr");
        assert_eq!(bound_addr.ip(), IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));

        let (tx_announce, _) = broadcast::channel(16);
        let (block_announce, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let server_onion_book = Arc::clone(&onion_book);
        let server_addr_book = Arc::clone(&addr_book);
        let server_task = tokio::spawn(serve_inbound_p2p(
            listener,
            chainstate,
            Arc::clone(&params),
            server_addr_book,
            Some(InboundOnionContext {
                onion_book: server_onion_book,
                local_onion: Some(crate::tor_control::SharedLocalOnionEndpoint::new(
                    local_onion.clone(),
                )),
            }),
            Arc::new(crate::peer_book::HeaderPeerBook::default()),
            Arc::new(crate::p2p::PeerRegistry::default()),
            Arc::new(crate::p2p::NetTotals::default()),
            16,
            Arc::new(Mutex::new(mempool::Mempool::new(1024 * 1024))),
            Arc::new(mempool::MempoolPolicy::standard(100, false)),
            Arc::new(MempoolMetrics::default()),
            Arc::new(Mutex::new(crate::fee_estimator::FeeEstimator::new(100))),
            ValidationFlags::default(),
            tx_announce,
            block_announce,
            shutdown_rx,
        ));

        let mut client = Peer::connect(
            bound_addr,
            params.message_start,
            PeerKind::Relay,
            Arc::new(crate::p2p::PeerRegistry::default()),
            Arc::new(crate::p2p::NetTotals::default()),
        )
        .await
        .expect("connect loopback");
        client.handshake(0).await.expect("handshake");
        assert!(client.wants_addrv2(), "server must negotiate sendaddrv2");

        // Server should self-advertise its local Tor v3 onion over addrv2 after handshake.
        let mut saw_self_onion = false;
        for _ in 0..8 {
            let (cmd, payload) = timeout(Duration::from_secs(2), client.read_message())
                .await
                .expect("read timeout")
                .expect("read message");
            if cmd == "addrv2" {
                let parsed = parse_addrv2_full(&payload).expect("parse self addrv2");
                assert!(
                    parsed.clearnet.is_empty(),
                    "Tor hidden service must never advertise clearnet IPs"
                );
                assert_eq!(parsed.tor_v3.len(), 1);
                assert_eq!(parsed.tor_v3[0].pubkey, local_pk);
                assert_eq!(parsed.tor_v3[0].port, 16125);
                saw_self_onion = true;
                break;
            }
        }
        assert!(
            saw_self_onion,
            "expected self .onion addrv2 after handshake"
        );

        // Send a new Tor v3 peer to the server via addrv2, then ask for getaddr.
        let gossip = build_tor_v3_addrv2_payload(
            &[(incoming_pk, 16125)],
            crate::p2p::NODE_NETWORK,
            1_700_000_100,
        );
        client
            .send_message("addrv2", &gossip)
            .await
            .expect("send gossip addrv2");
        client.send_getaddr().await.expect("send getaddr");

        let mut reply_pubkeys = Vec::new();
        for _ in 0..8 {
            let (cmd, payload) = timeout(Duration::from_secs(2), client.read_message())
                .await
                .expect("read timeout")
                .expect("read message");
            if cmd == "addrv2" {
                let parsed = parse_addrv2_full(&payload).expect("parse getaddr addrv2");
                assert!(parsed.clearnet.is_empty());
                reply_pubkeys = parsed.tor_v3.into_iter().map(|e| e.pubkey).collect();
                break;
            }
        }
        assert!(reply_pubkeys.contains(&local_pk));
        assert!(reply_pubkeys.contains(&known_pk));
        assert!(reply_pubkeys.contains(&incoming_pk));
        assert_eq!(
            addr_book.len(),
            0,
            "clearnet AddrBook must stay completely isolated from .onion peers"
        );
        assert_eq!(onion_book.len(), 2);

        let _ = shutdown_tx.send(true);
        drop(client);
        server_task.await.expect("server join").expect("server ok");
        let _ = std::fs::remove_dir_all(&tmp_path);
    }

    #[tokio::test]
    async fn bip157_handlers_serve_cfilters_cfheaders_cfcheckpt_and_penalize_bad_ranges() {
        use crate::p2p::{
            build_getcfcheckpt_payload, build_getcfheaders_payload, build_getcfilters_payload,
            parse_cfcheckpt, parse_cfheaders, parse_cfilter, GetCFCheckpt, GetCFHeaders,
            GetCFilters, NetTotals, PeerRegistry,
        };
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::gcs_filter::{
            compute_filter_header, encode_filter_header_record, BasicBlockFilter,
        };
        use fluxd_chainstate::index::{
            status_with_block, status_with_header, ChainIndex, HeaderEntry,
        };
        use fluxd_chainstate::state::ChainStateOptions;
        use fluxd_storage::memory::MemoryStore;
        use fluxd_storage::{Column, WriteBatch};

        let magic = [0x24, 0xe9, 0x27, 0x64];
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("fluxd-bip157-p2p-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&dir, 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(&dir, "undo", 10_000_000).expect("undo");
        let opts = ChainStateOptions {
            block_filter_index: true,
            ..ChainStateOptions::standard()
        };
        let chainstate = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            blocks,
            undo,
            1024,
            opts,
        ));
        let index = ChainIndex::new(Arc::clone(&store));

        // Seed a synthetic 2,005-block active chain of headers + compact filters + filter headers
        // directly in the store so we exercise checkpoints at heights 1000 and 2000 as well as
        // oversized range caps (> 1000 for getcfilters, > 2000 for getcfheaders).
        let tip_height: i32 = 2_004;
        let mut hashes = Vec::with_capacity((tip_height + 1) as usize);
        let mut expected_filters = Vec::with_capacity((tip_height + 1) as usize);
        let mut expected_filter_hashes = Vec::with_capacity((tip_height + 1) as usize);
        let mut expected_filter_headers = Vec::with_capacity((tip_height + 1) as usize);

        let mut prev_block_hash = [0u8; 32];
        let mut prev_filter_header = [0u8; 32];
        let mut batch = WriteBatch::new();
        for h in 0..=tip_height {
            let mut hash = [0u8; 32];
            hash[0..4].copy_from_slice(&(h as u32).to_le_bytes());
            hash[31] = 0xa5;
            let script = format!("script-{h}");
            let filter = BasicBlockFilter::build(&hash, &[script.as_bytes()]);
            let fh = filter.filter_hash();
            let fhdr = compute_filter_header(&fh, &prev_filter_header);

            let entry = HeaderEntry {
                prev_hash: prev_block_hash,
                skip_hash: prev_block_hash,
                height: h,
                time: 1_700_000_000 + (h as u32) * 120,
                bits: 0x200f_0f0f,
                chainwork: [0u8; 32],
                status: status_with_block(status_with_header(0)),
            };
            index.put_header(&mut batch, &hash, &entry);
            index.set_height_hash(&mut batch, h, &hash);
            batch.put(Column::BlockFilter, hash, filter.content.clone());
            batch.put(
                Column::BlockFilterHeader,
                hash,
                encode_filter_header_record(&fh, &fhdr),
            );

            hashes.push(hash);
            expected_filters.push(filter.content);
            expected_filter_hashes.push(fh);
            expected_filter_headers.push(fhdr);
            prev_block_hash = hash;
            prev_filter_header = fhdr;
        }
        index.set_best_block(&mut batch, &prev_block_hash);
        index.set_best_header(&mut batch, &prev_block_hash);
        chainstate.commit_batch(batch).expect("seed chain");
        chainstate
            .publish_rebuilt_index(
                SecondaryIndex::BlockFilter,
                &chainstate.best_block().unwrap().unwrap(),
            )
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let reg = Arc::new(PeerRegistry::default());
        let totals = Arc::new(NetTotals::default());
        let (client_res, accept_res) = tokio::join!(
            Peer::connect(
                addr,
                magic,
                PeerKind::Relay,
                Arc::clone(&reg),
                Arc::clone(&totals)
            ),
            listener.accept()
        );
        let mut client = client_res.expect("client connect");
        let (server_stream, remote_addr) = accept_res.expect("accept");
        let mut server_peer = Peer::from_inbound(
            server_stream,
            remote_addr,
            magic,
            PeerKind::Relay,
            reg,
            totals,
        );
        let mut limiter = InboundRateLimiter::new();
        let book = Arc::new(crate::peer_book::HeaderPeerBook::default());
        let mut misbehavior = InboundMisbehavior::new("198.51.100.9".parse().unwrap(), book);

        // 1. getcfilters for heights 1..=3 sent over wire via Peer::send_getcfilters returns
        //    3 exact `cfilter` messages.
        let req = GetCFilters {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            start_height: 1,
            stop_hash: hashes[3],
        };
        client
            .send_getcfilters(&req)
            .await
            .expect("send getcfilters");
        let (in_cmd, in_payload) = server_peer.read_message().await.expect("server read");
        assert_eq!(in_cmd, "getcfilters");
        handle_getcfilters(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &in_payload,
        )
        .await
        .expect("handle getcfilters");
        for h in 1..=3usize {
            let (cmd, payload) = client.read_message().await.expect("read cfilter");
            assert_eq!(cmd, "cfilter");
            let parsed = parse_cfilter(&payload).expect("parse cfilter");
            assert_eq!(parsed.filter_type, BIP157_FILTER_TYPE_BASIC);
            assert_eq!(parsed.block_hash, hashes[h]);
            assert_eq!(parsed.filter, expected_filters[h]);
        }

        // 2. getcfheaders for heights 5..=10 returns prev_filter_header[4] and hashes 5..=10.
        let req = GetCFHeaders {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            start_height: 5,
            stop_hash: hashes[10],
        };
        client
            .send_getcfheaders(&req)
            .await
            .expect("send getcfheaders");
        let (in_cmd, in_payload) = server_peer.read_message().await.expect("server read");
        assert_eq!(in_cmd, "getcfheaders");
        handle_getcfheaders(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &in_payload,
        )
        .await
        .expect("handle getcfheaders");
        let (cmd, payload) = client.read_message().await.expect("read cfheaders");
        assert_eq!(cmd, "cfheaders");
        let parsed = parse_cfheaders(&payload).expect("parse cfheaders");
        assert_eq!(parsed.stop_hash, hashes[10]);
        assert_eq!(parsed.prev_filter_header, expected_filter_headers[4]);
        assert_eq!(parsed.filter_hashes, expected_filter_hashes[5..=10]);

        // 3. getcfcheckpt at height 2004 returns exact checkpoints at heights 1000 and 2000.
        let req = GetCFCheckpt {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: hashes[2_004],
        };
        client
            .send_getcfcheckpt(&req)
            .await
            .expect("send getcfcheckpt");
        let (in_cmd, in_payload) = server_peer.read_message().await.expect("server read");
        assert_eq!(in_cmd, "getcfcheckpt");
        let cfcheckpt_cache = Arc::new(CfCheckptCache::default());
        handle_getcfcheckpt(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &cfcheckpt_cache,
            &in_payload,
        )
        .await
        .expect("handle getcfcheckpt");
        let (cmd, payload) = client.read_message().await.expect("read cfcheckpt");
        assert_eq!(cmd, "cfcheckpt");
        let parsed = parse_cfcheckpt(&payload).expect("parse cfcheckpt");
        assert_eq!(parsed.stop_hash, hashes[2_004]);
        assert_eq!(
            parsed.filter_headers,
            vec![
                expected_filter_headers[1_000],
                expected_filter_headers[2_000]
            ]
        );

        // 4. Oversized range (> 1000 filters) and inverted range must penalize without sending.
        assert_eq!(misbehavior.score, 0);
        let oversized_filters = GetCFilters {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            start_height: 0,
            stop_hash: hashes[1_000], // 1001 filters > 1000
        };
        handle_getcfilters(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &build_getcfilters_payload(&oversized_filters),
        )
        .await
        .expect("oversized getcfilters");
        assert_eq!(misbehavior.score, 20);

        let oversized_headers = GetCFHeaders {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            start_height: 0,
            stop_hash: hashes[2_000], // 2001 headers > 2000
        };
        handle_getcfheaders(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &build_getcfheaders_payload(&oversized_headers),
        )
        .await
        .expect("oversized getcfheaders");
        assert_eq!(misbehavior.score, 40);

        let inverted = GetCFilters {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            start_height: 10,
            stop_hash: hashes[5],
        };
        handle_getcfilters(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &build_getcfilters_payload(&inverted),
        )
        .await
        .expect("inverted getcfilters");
        assert_eq!(misbehavior.score, 60);

        // 5. Unsupported filter type is safely ignored with no score bump and no reply.
        let unsupported = GetCFilters {
            filter_type: 99,
            start_height: 0,
            stop_hash: hashes[1],
        };
        handle_getcfilters(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &build_getcfilters_payload(&unsupported),
        )
        .await
        .expect("unsupported filter type");
        assert_eq!(misbehavior.score, 60);

        // 6. When block_filter_index is disabled, all 3 BIP 157 requests are ignored cleanly.
        let disabled_cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            FlatFileStore::new(&dir, 10_000_000).expect("blocks"),
            FlatFileStore::new_with_prefix(&dir, "undo", 10_000_000).expect("undo"),
            1024,
            ChainStateOptions::standard(),
        ));
        handle_getcfilters(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &disabled_cs,
            &build_getcfilters_payload(&GetCFilters {
                filter_type: BIP157_FILTER_TYPE_BASIC,
                start_height: 0,
                stop_hash: hashes[1],
            }),
        )
        .await
        .expect("disabled getcfilters");
        handle_getcfheaders(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &disabled_cs,
            &build_getcfheaders_payload(&GetCFHeaders {
                filter_type: BIP157_FILTER_TYPE_BASIC,
                start_height: 0,
                stop_hash: hashes[1],
            }),
        )
        .await
        .expect("disabled getcfheaders");
        handle_getcfcheckpt(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &disabled_cs,
            &cfcheckpt_cache,
            &build_getcfcheckpt_payload(&GetCFCheckpt {
                filter_type: BIP157_FILTER_TYPE_BASIC,
                stop_hash: hashes[1],
            }),
        )
        .await
        .expect("disabled getcfcheckpt");
        assert_eq!(misbehavior.score, 60);

        // Verify nothing was sent by those invalid/ignored requests.
        assert!(
            timeout(Duration::from_millis(50), client.read_message())
                .await
                .is_err(),
            "invalid/ignored BIP 157 requests must not emit any response frames"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn getcfcheckpt_cache_hits_on_repeat_and_invalidates_on_tip_change() {
        use crate::p2p::{build_getcfcheckpt_payload, parse_cfcheckpt, GetCFCheckpt};
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::index::{status_with_block, ChainIndex, HeaderEntry};
        use fluxd_chainstate::state::ChainStateOptions;
        use fluxd_primitives::hash::sha256d;
        use fluxd_storage::memory::MemoryStore;
        use fluxd_storage::WriteBatch;

        let dir = std::env::temp_dir().join(format!(
            "fluxd-cfcheckpt-cache-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(&dir, 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(&dir, "undo", 10_000_000).expect("undo");
        let chainstate = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            blocks,
            undo,
            1024,
            ChainStateOptions {
                block_filter_index: true,
                ..ChainStateOptions::standard()
            },
        ));
        let index = ChainIndex::new(Arc::clone(&store));

        // Seed 2,005 heights (0..=2004) with valid BIP 157 filter headers.
        let mut hashes = Vec::with_capacity(2_006);
        let mut expected_filter_headers = Vec::with_capacity(2_006);
        let mut prev_block = [0u8; 32];
        let mut prev_filter_header = [0u8; 32];
        let mut batch = WriteBatch::new();
        for h in 0..=2_004i32 {
            let block_hash = sha256d(&h.to_le_bytes());
            let entry = HeaderEntry {
                prev_hash: prev_block,
                skip_hash: [0u8; 32],
                height: h,
                time: 1_700_000_000 + h as u32,
                bits: 0x207fffff,
                chainwork: [0u8; 32],
                status: status_with_block(0),
            };
            index.put_header(&mut batch, &block_hash, &entry);
            index.set_height_hash(&mut batch, h, &block_hash);

            let filter_bytes = vec![(h & 0xff) as u8, ((h >> 8) & 0xff) as u8];
            let filter_hash = sha256d(&filter_bytes);
            let filter_header = fluxd_chainstate::gcs_filter::compute_filter_header(
                &filter_hash,
                &prev_filter_header,
            );
            batch.put(fluxd_storage::Column::BlockFilter, block_hash, filter_bytes);
            batch.put(
                fluxd_storage::Column::BlockFilterHeader,
                block_hash,
                fluxd_chainstate::gcs_filter::encode_filter_header_record(
                    &filter_hash,
                    &filter_header,
                ),
            );
            prev_block = block_hash;
            prev_filter_header = filter_header;
            hashes.push(block_hash);
            expected_filter_headers.push(filter_header);
        }
        index.set_best_header(&mut batch, &hashes[2_004]);
        index.set_best_block(&mut batch, &hashes[2_004]);
        chainstate.commit_batch(batch).expect("commit chain");
        chainstate
            .publish_rebuilt_index(
                SecondaryIndex::BlockFilter,
                &chainstate.best_block().unwrap().unwrap(),
            )
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let registry = Arc::new(crate::p2p::PeerRegistry::default());
        let totals = Arc::new(crate::p2p::NetTotals::default());
        let magic = [0xaa, 0xbb, 0xcc, 0xdd];
        let (client_res, accept_res) = tokio::join!(
            Peer::connect(
                addr,
                magic,
                PeerKind::Relay,
                Arc::clone(&registry),
                Arc::clone(&totals)
            ),
            listener.accept()
        );
        let mut client = client_res.expect("client connect");
        let (server_stream, remote) = accept_res.expect("accept");
        let mut server_peer = Peer::from_inbound(
            server_stream,
            remote,
            magic,
            PeerKind::Relay,
            registry,
            totals,
        );
        let mut limiter = InboundRateLimiter::new();
        let peer_book = Arc::new(crate::peer_book::HeaderPeerBook::default());
        let mut misbehavior = InboundMisbehavior::new(remote.ip(), peer_book);
        let cache = Arc::new(CfCheckptCache::new(2));

        let req_payload = build_getcfcheckpt_payload(&GetCFCheckpt {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: hashes[2_004],
        });

        // 1. First request misses cache and populates it.
        handle_getcfcheckpt(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &cache,
            &req_payload,
        )
        .await
        .expect("first getcfcheckpt");
        let (cmd1, p1) = timeout(Duration::from_secs(5), client.read_message())
            .await
            .expect("read 1 timeout")
            .expect("read 1");
        assert_eq!(cmd1, "cfcheckpt");
        let parsed1 = parse_cfcheckpt(&p1).expect("parse 1");
        assert_eq!(
            parsed1.filter_headers,
            vec![
                expected_filter_headers[1_000],
                expected_filter_headers[2_000]
            ]
        );
        assert_eq!(cache.stats(), (0, 1, 1));

        // 2. Repeated request with the same tip hits the cache.
        handle_getcfcheckpt(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &cache,
            &req_payload,
        )
        .await
        .expect("second getcfcheckpt");
        let (cmd2, p2) = timeout(Duration::from_secs(5), client.read_message())
            .await
            .expect("read 2 timeout")
            .expect("read 2");
        assert_eq!(cmd2, "cfcheckpt");
        assert_eq!(
            parse_cfcheckpt(&p2).expect("parse 2").filter_headers,
            parsed1.filter_headers
        );
        assert_eq!(cache.stats(), (1, 1, 1));

        // 3. Advancing tip invalidates previous (filter_type, stop_hash, tip_hash) key.
        let h_next = 2_005i32;
        let next_hash = sha256d(&h_next.to_le_bytes());
        let mut b_next = WriteBatch::new();
        index.put_header(
            &mut b_next,
            &next_hash,
            &HeaderEntry {
                prev_hash: hashes[2_004],
                skip_hash: [0u8; 32],
                height: h_next,
                time: 1_700_002_005,
                bits: 0x207fffff,
                chainwork: [0u8; 32],
                status: status_with_block(0),
            },
        );
        index.set_height_hash(&mut b_next, h_next, &next_hash);
        let filter_bytes = vec![0x05, 0x08];
        let filter_hash = sha256d(&filter_bytes);
        let filter_header =
            fluxd_chainstate::gcs_filter::compute_filter_header(&filter_hash, &prev_filter_header);
        b_next.put(fluxd_storage::Column::BlockFilter, next_hash, filter_bytes);
        b_next.put(
            fluxd_storage::Column::BlockFilterHeader,
            next_hash,
            fluxd_chainstate::gcs_filter::encode_filter_header_record(&filter_hash, &filter_header),
        );
        index.set_best_header(&mut b_next, &next_hash);
        index.set_best_block(&mut b_next, &next_hash);
        chainstate.commit_batch(b_next).expect("commit next block");
        chainstate
            .publish_rebuilt_index(
                SecondaryIndex::BlockFilter,
                &chainstate.best_block().unwrap().unwrap(),
            )
            .unwrap();

        handle_getcfcheckpt(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &cache,
            &req_payload,
        )
        .await
        .expect("post-tip-change getcfcheckpt");
        let (cmd3, p3) = timeout(Duration::from_secs(5), client.read_message())
            .await
            .expect("read 3 timeout")
            .expect("read 3");
        assert_eq!(cmd3, "cfcheckpt");
        assert_eq!(
            parse_cfcheckpt(&p3).expect("parse 3").filter_headers,
            parsed1.filter_headers
        );
        assert_eq!(cache.stats(), (1, 2, 2));

        // 4. LRU capacity bound (capacity = 2) evicts oldest entry on 3rd distinct key.
        let req_next = build_getcfcheckpt_payload(&GetCFCheckpt {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: next_hash,
        });
        handle_getcfcheckpt(
            &mut server_peer,
            &mut limiter,
            &mut misbehavior,
            &chainstate,
            &cache,
            &req_next,
        )
        .await
        .expect("evicting getcfcheckpt");
        let (_cmd4, _p4) = timeout(Duration::from_secs(5), client.read_message())
            .await
            .expect("read 4 timeout")
            .expect("read 4");
        let (hits, misses, len) = cache.stats();
        assert_eq!(hits, 1);
        assert_eq!(misses, 3);
        assert_eq!(len, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inbound_misbehavior_persists_across_reconnects_and_throttles_netgroups_without_banning_bystanders(
    ) {
        let book = Arc::new(crate::peer_book::HeaderPeerBook::default());
        let ip: IpAddr = "198.51.100.77".parse().expect("ip");
        let t0 = Instant::now();

        // Connection 1 accrues 60 points (below 100) and disconnects cleanly.
        let mut conn1 = InboundMisbehavior::new(ip, Arc::clone(&book));
        assert!(conn1.record_at(60, "bad payload 1", t0).is_ok());
        assert!(!book.is_ip_banned(ip));

        // Reconnecting immediately with a fresh InboundMisbehavior carries cumulative IP score:
        // 50 more points reaches 110 and triggers a ban instead of evading the threshold.
        let mut conn2 = InboundMisbehavior::new(ip, Arc::clone(&book));
        assert!(conn2.record_at(50, "bad payload 2", t0).is_err());
        assert!(book.is_ip_banned(ip));

        // Netgroup throttling tightens inbound cap to 1 without banning innocent bystanders.
        let manager = InboundSlotManager::with_limits(8, 4, 4, 8);
        let a1: SocketAddr = "203.0.113.10:16125".parse().unwrap();
        let a2: SocketAddr = "203.0.113.11:16125".parse().unwrap();
        let _p1 = manager
            .try_admit_with_total(a1, t0, 0, 8, true)
            .expect("first peer in throttled netgroup admitted");
        assert!(
            manager.try_admit_with_total(a2, t0, 1, 8, true).is_err(),
            "second peer in throttled netgroup must be refused"
        );
    }

    #[test]
    fn inbound_slot_eviction_protects_useful_long_lived_and_diverse_peers() {
        let now = Instant::now();
        // Capacity 12, max_per_ip=4, max_per_netgroup=8, max_loopback=12
        let manager = InboundSlotManager::with_limits(12, 4, 8, 12);
        let mut permits = Vec::new();

        // 1. Long-lived diverse peer relaying blocks (must be protected).
        let block_peer: SocketAddr = "198.51.100.1:16125".parse().unwrap();
        let p_block = manager
            .try_admit(block_peer, now)
            .expect("admit block peer");
        manager.note_valid_block(p_block.permit.id(), now + Duration::from_secs(50));
        permits.push(p_block);

        // 2. Long-lived diverse peer relaying txs (must be protected).
        let tx_peer: SocketAddr = "203.0.113.1:16125".parse().unwrap();
        let p_tx = manager
            .try_admit(tx_peer, now + Duration::from_secs(1))
            .expect("admit tx peer");
        manager.note_valid_tx(p_tx.permit.id(), now + Duration::from_secs(55));
        permits.push(p_tx);

        // 3. Six more diverse long-lived peers from unique /16 netgroups.
        for i in 1u8..=6 {
            let addr: SocketAddr = format!("45.{i}.1.1:16125").parse().unwrap();
            permits.push(
                manager
                    .try_admit(addr, now + Duration::from_secs(2 + i as u64))
                    .expect("admit diverse"),
            );
        }

        // 4. Four idle peers all in the same crowded 91.20.0.0/16 netgroup;
        //    the youngest one (91.20.1.4) should be selected for eviction first.
        let crowded_addrs: Vec<SocketAddr> = (1u8..=4)
            .map(|i| format!("91.20.1.{i}:16125").parse().unwrap())
            .collect();
        for (idx, addr) in crowded_addrs.iter().enumerate() {
            permits.push(
                manager
                    .try_admit(*addr, now + Duration::from_secs(100 + idx as u64))
                    .expect("admit crowded"),
            );
        }

        // Now at full capacity (12). A new peer from a fresh netgroup must evict the youngest
        // idle peer from the crowded 91.20.0.0/16 netgroup (91.20.1.4), NOT the block/tx/old peers.
        let newcomer: SocketAddr = "104.22.1.1:16125".parse().unwrap();
        let admitted = manager
            .try_admit(newcomer, now + Duration::from_secs(200))
            .expect("evict crowded idle peer");
        let (evicted_addr, evict_tx) = admitted.evicted_peer.expect("should evict a victim");
        assert_eq!(evicted_addr, crowded_addrs[3]);
        let _ = evict_tx.send(());
        drop(permits);
    }

    #[tokio::test]
    async fn request_txids_limited_enforces_send_rate_limiter() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let registry = Arc::new(crate::p2p::PeerRegistry::default());
        let totals = Arc::new(crate::p2p::NetTotals::default());
        let magic = [0xaa, 0xbb, 0xcc, 0xdd];
        let (client_res, accept_res) = tokio::join!(
            Peer::connect(
                addr,
                magic,
                PeerKind::Relay,
                Arc::clone(&registry),
                Arc::clone(&totals)
            ),
            listener.accept()
        );
        let _client = client_res.expect("client");
        let (server_stream, remote) = accept_res.expect("accept");
        let mut server_peer = Peer::from_inbound(
            server_stream,
            remote,
            magic,
            PeerKind::Relay,
            registry,
            totals,
        );
        let mut limiter = InboundRateLimiter::new();
        // Exhaust send window to just below one getdata payload size.
        limiter
            .note_send(INBOUND_MAX_BYTES_SENT_PER_WINDOW - 8)
            .expect("pre-fill send budget");
        let err = request_txids_limited(&mut server_peer, &mut limiter, &[[0x42; 32]])
            .await
            .expect_err("request_txids_limited must enforce send byte rate limit");
        assert!(
            err.contains("rate limit") && err.contains("send"),
            "unexpected error: {err}"
        );
    }
}
