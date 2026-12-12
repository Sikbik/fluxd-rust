use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Instant as StdInstant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::index_readiness::SecondaryIndex;
use fluxd_chainstate::state::ChainState;
use fluxd_consensus::constants::{PROTOCOL_VERSION, SENDHEADERS_VERSION};
use fluxd_primitives::block::{BlockHeader, CompactBlockHeader};
use fluxd_primitives::compact_block::{BlockTransactions, BlockTransactionsRequest, CompactBlock};
use fluxd_primitives::encoding::{Decoder, Encoder};
use fluxd_primitives::hash::sha256d;
use tokio::net::TcpStream;
use tokio::time::{timeout_at, Duration, Instant};

pub use crate::flux_v2_transport::{
    P2pTransport, TransportPreference, TransportVersion, NODE_FLUX_V2,
};
use crate::flux_v2_transport::{
    V2_PROBE_TIMEOUT_SECS, V2_PROXY_HANDSHAKE_TIMEOUT_SECS, V2_STRICT_HANDSHAKE_TIMEOUT_SECS,
    V2_STRICT_PROXY_HANDSHAKE_TIMEOUT_SECS,
};

const MAX_PAYLOAD_SIZE: usize = 4 * 1024 * 1024;
#[cfg(test)]
const MAX_BLOCK_PAYLOAD_SIZE: usize = 2_000_000 + 4_096;
const MAX_HANDSHAKE_PAYLOAD_SIZE: usize = 64 * 1024;
const MAX_HEADERS_RESULTS: usize = 160;
pub const MAX_CMPHEADERS_RESULTS: usize = 2000;
const MAX_ADDR_RESULTS: usize = 1000;
const MAX_INV_RESULTS: usize = 50_000;
const MIN_PEER_PROTO_VERSION: i32 = 170_002;
#[cfg(test)]
const READ_BUF_SHRINK_THRESHOLD: usize = 256 * 1024;
pub const NODE_NETWORK: u64 = 1;
/// BIP 157 compact block filter serving bit (1 << 6).
pub const NODE_COMPACT_FILTERS: u64 = 1 << 6;
pub const NODE_NETWORK_LIMITED: u64 = 1 << 10;
/// BIP 157 basic filter type (`0x00`).
pub const BIP157_FILTER_TYPE_BASIC: u8 = 0x00;
/// Maximum number of filters per BIP 157 `getcfilters` request.
pub const BIP157_MAX_CFILTERS_RANGE: u32 = 1_000;
/// Maximum number of filter headers per BIP 157 `getcfheaders` request.
pub const BIP157_MAX_CFHEADERS_RANGE: u32 = 2_000;
/// Block height stride between BIP 157 `cfcheckpt` filter header checkpoints.
pub const BIP157_CFCHECKPT_INTERVAL: u32 = 1_000;
#[allow(dead_code)]
const MAX_CFCHECKPT_HEADERS: usize = 100_000;
pub const MSG_TX: u32 = 1;
pub const MSG_BLOCK: u32 = 2;
/// Flux v9.1.0 BIP 152 compact block inv type (11; type 4 is MSG_SPORK on Flux).
pub const MSG_CMPCT_BLOCK: u32 = 11;
const SOCKS5_CONNECT_TIMEOUT_SECS: u64 = 30;
const HANDSHAKE_READ_TIMEOUT_SECS: u64 = 30;
const MAX_SUBVERSION_LENGTH: usize = 256;
const MAX_RECENT_LOCAL_NONCES: usize = 256;
const MAX_V1_FALLBACK_CACHE: usize = 4096;
const MAX_V2_HINT_CACHE: usize = 4096;
const V1_FALLBACK_TTL_SECS: u64 = 3600;
const V2_HINT_TTL_SECS: u64 = 24 * 60 * 60;
pub const USER_AGENT: &str = concat!("/FluxdRust:", env!("CARGO_PKG_VERSION"), "/");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerKind {
    Block,
    Header,
    Relay,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PeerTransportSummary {
    pub total: usize,
    pub v1: usize,
    pub v2: usize,
}

#[derive(Clone, Debug)]
pub struct PeerInfoSnapshot {
    pub addr: SocketAddr,
    pub remote_host: Option<String>,
    pub kind: PeerKind,
    pub inbound: bool,
    pub version: i32,
    pub services: u64,
    pub user_agent: String,
    pub start_height: i32,
    pub connected_since: SystemTime,
    pub last_send: SystemTime,
    pub last_recv: SystemTime,
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub transport_protocol: TransportVersion,
    pub v2_session_id: Option<String>,
}

impl PeerInfoSnapshot {
    pub fn display_addr(&self) -> String {
        self.remote_host
            .clone()
            .unwrap_or_else(|| self.addr.to_string())
    }
}

#[derive(Clone, Debug)]
struct PeerEntry {
    addr: SocketAddr,
    remote_host: Option<String>,
    kind: PeerKind,
    inbound: bool,
    version: i32,
    services: u64,
    user_agent: String,
    start_height: i32,
    connected_since: SystemTime,
    last_send: SystemTime,
    last_recv: SystemTime,
    bytes_sent: u64,
    bytes_recv: u64,
    transport_protocol: TransportVersion,
    v2_session_id: Option<String>,
}

#[derive(Debug, Default)]
struct V2HintCache {
    entries: HashMap<SocketAddr, (StdInstant, u64)>,
    next_seq: u64,
}

#[derive(Debug)]
pub struct PeerRegistry {
    next_id: AtomicU64,
    local_services: AtomicU64,
    filter_chain: OnceLock<Weak<ChainState<crate::Store>>>,
    v2_only: bool,
    recent_local_nonces: Mutex<VecDeque<u64>>,
    peers: Mutex<HashMap<u64, PeerEntry>>,
    disconnect_requests: Mutex<HashSet<SocketAddr>>,
    v1_only_peers: Mutex<HashMap<SocketAddr, StdInstant>>,
    v2_hint_peers: Mutex<V2HintCache>,
}

impl Default for PeerRegistry {
    fn default() -> Self {
        Self::new_with_services(NODE_NETWORK)
    }
}

impl PeerRegistry {
    pub fn new_with_services(local_services: u64) -> Self {
        Self::new_with_transport(local_services, false)
    }

    pub fn new_with_transport(mut local_services: u64, v2_only: bool) -> Self {
        if v2_only {
            local_services |= NODE_FLUX_V2;
        }
        Self {
            next_id: AtomicU64::new(0),
            local_services: AtomicU64::new(local_services),
            filter_chain: OnceLock::new(),
            v2_only,
            recent_local_nonces: Mutex::new(VecDeque::with_capacity(MAX_RECENT_LOCAL_NONCES)),
            peers: Mutex::new(HashMap::new()),
            disconnect_requests: Mutex::new(HashSet::new()),
            v1_only_peers: Mutex::new(HashMap::new()),
            v2_hint_peers: Mutex::new(V2HintCache::default()),
        }
    }

    pub(crate) fn track_filter_index(&self, chain: &Arc<ChainState<crate::Store>>) {
        let _ = self.filter_chain.set(Arc::downgrade(chain));
    }

    pub fn local_services(&self) -> u64 {
        let services = self.local_services.load(Ordering::Relaxed) & !NODE_COMPACT_FILTERS;
        if services & NODE_NETWORK != 0
            && self
                .filter_chain
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|chain| chain.index_ready(SecondaryIndex::BlockFilter))
        {
            services | NODE_COMPACT_FILTERS
        } else {
            services
        }
    }

    /// A snapshot contains neither historical bodies nor the compact filter chain.
    /// Re-evaluate the retained window on restart before advertising limited history.
    pub fn restrict_snapshot_services(&self, blocks_above_base: i32) {
        let mut services =
            self.local_services() & !(NODE_NETWORK | NODE_NETWORK_LIMITED | NODE_COMPACT_FILTERS);
        if blocks_above_base >= 288 {
            services |= NODE_NETWORK_LIMITED;
        }
        self.local_services.store(services, Ordering::Relaxed);
    }

    pub fn v2_transport_enabled(&self) -> bool {
        (self.local_services.load(Ordering::Relaxed) & NODE_FLUX_V2) != 0
    }

    pub fn v2_only(&self) -> bool {
        self.v2_only
    }

    /// Marks `addr` as legacy v1-only (e.g. after a clean opportunistic v2 fallback) without
    /// banning or penalizing the peer.
    pub fn mark_peer_v1_only(&self, addr: SocketAddr) {
        let now = StdInstant::now();
        if let Ok(mut cache) = self.v1_only_peers.lock() {
            let ttl = Duration::from_secs(V1_FALLBACK_TTL_SECS);
            if !cache.contains_key(&addr) && cache.len() >= MAX_V1_FALLBACK_CACHE {
                cache.retain(|_, ts| now.saturating_duration_since(*ts) < ttl);
                if cache.len() >= MAX_V1_FALLBACK_CACHE {
                    if let Some(oldest) = cache
                        .iter()
                        .min_by_key(|(_, ts)| *ts)
                        .map(|(peer, _)| *peer)
                    {
                        cache.remove(&oldest);
                    }
                }
            }
            cache.insert(addr, now);
        }
        if let Ok(mut hints) = self.v2_hint_peers.lock() {
            hints.entries.remove(&addr);
        }
    }

    pub fn clear_peer_v1_only(&self, addr: SocketAddr) {
        if let Ok(mut cache) = self.v1_only_peers.lock() {
            cache.remove(&addr);
        }
    }

    pub fn is_peer_v1_only(&self, addr: SocketAddr) -> bool {
        let now = StdInstant::now();
        let ttl = Duration::from_secs(V1_FALLBACK_TTL_SECS);
        let Ok(mut cache) = self.v1_only_peers.lock() else {
            return false;
        };
        match cache.get(&addr).copied() {
            Some(ts) if now.saturating_duration_since(ts) < ttl => true,
            Some(_) => {
                cache.remove(&addr);
                false
            }
            None => false,
        }
    }

    /// Records a hint that `addr` may support Flux v2 (from `NODE_FLUX_V2` service flags,
    /// `peers.json`, `addr`/`addrv2` gossip, or manual `--addnode`/`--header-peer` config).
    ///
    /// Entries expire after `V2_HINT_TTL_SECS` (24h). When at capacity (`MAX_V2_HINT_CACHE`),
    /// expired entries are pruned first and then the oldest entry is evicted so unauthenticated
    /// `addr` gossip cannot permanently freeze the cache full.
    pub fn note_peer_v2_capable(&self, addr: SocketAddr) {
        self.note_peer_v2_capable_at(addr, StdInstant::now());
    }

    fn note_peer_v2_capable_at(&self, addr: SocketAddr, now: StdInstant) {
        if self.is_peer_v1_only(addr) {
            return;
        }
        if let Ok(mut cache) = self.v2_hint_peers.lock() {
            let ttl = Duration::from_secs(V2_HINT_TTL_SECS);
            if !cache.entries.contains_key(&addr) && cache.entries.len() >= MAX_V2_HINT_CACHE {
                cache
                    .entries
                    .retain(|_, (ts, _)| now.saturating_duration_since(*ts) < ttl);
                if cache.entries.len() >= MAX_V2_HINT_CACHE {
                    if let Some(oldest) = cache
                        .entries
                        .iter()
                        .min_by_key(|(_, (ts, seq))| (*ts, *seq))
                        .map(|(peer, _)| *peer)
                    {
                        cache.entries.remove(&oldest);
                    }
                }
            }
            cache.next_seq = cache.next_seq.saturating_add(1);
            let seq = cache.next_seq;
            cache.entries.insert(addr, (now, seq));
        }
    }

    /// Returns whether `addr` currently has an unexpired v2 transport capability hint.
    pub fn has_v2_hint(&self, addr: SocketAddr) -> bool {
        self.has_v2_hint_at(addr, StdInstant::now())
    }

    fn has_v2_hint_at(&self, addr: SocketAddr, now: StdInstant) -> bool {
        let ttl = Duration::from_secs(V2_HINT_TTL_SECS);
        let Ok(mut cache) = self.v2_hint_peers.lock() else {
            return false;
        };
        match cache.entries.get(&addr).copied() {
            Some((ts, _)) if now.saturating_duration_since(ts) < ttl => true,
            Some(_) => {
                cache.entries.remove(&addr);
                false
            }
            None => false,
        }
    }

    /// Resolves the outbound transport preference for `addr` based on local flags, known
    /// `NODE_FLUX_V2` hints, and the v1-only fallback cache.
    pub fn outbound_transport_preference(&self, addr: SocketAddr) -> TransportPreference {
        if self.v2_only {
            return TransportPreference::V2Only;
        }
        if !self.v2_transport_enabled() || self.is_peer_v1_only(addr) {
            return TransportPreference::V1Only;
        }
        if self.has_v2_hint(addr) {
            TransportPreference::V2WithV1Fallback
        } else {
            TransportPreference::V1Only
        }
    }

    pub fn generate_local_nonce(&self) -> u64 {
        let nonce = loop {
            let candidate: u64 = rand::random();
            if candidate != 0 {
                break candidate;
            }
        };
        if let Ok(mut nonces) = self.recent_local_nonces.lock() {
            if nonces.len() >= MAX_RECENT_LOCAL_NONCES {
                nonces.pop_front();
            }
            nonces.push_back(nonce);
        }
        nonce
    }

    pub fn is_local_nonce(&self, nonce: u64) -> bool {
        if nonce == 0 {
            return false;
        }
        self.recent_local_nonces
            .lock()
            .map(|nonces| nonces.contains(&nonce))
            .unwrap_or(false)
    }
    fn register_internal(
        &self,
        addr: SocketAddr,
        remote_host: Option<String>,
        kind: PeerKind,
        inbound: bool,
        transport_protocol: TransportVersion,
        v2_session_id: Option<String>,
    ) -> u64 {
        let now = SystemTime::now();
        let entry = PeerEntry {
            addr,
            remote_host,
            kind,
            inbound,
            version: 0,
            services: 0,
            user_agent: String::new(),
            start_height: -1,
            connected_since: now,
            last_send: now,
            last_recv: now,
            bytes_sent: 0,
            bytes_recv: 0,
            transport_protocol,
            v2_session_id,
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut peers) = self.peers.lock() {
            peers.insert(id, entry);
        }
        id
    }

    pub fn request_disconnect(&self, addr: SocketAddr) {
        if let Ok(mut requests) = self.disconnect_requests.lock() {
            requests.insert(addr);
        }
    }

    pub fn take_disconnect_request(&self, addr: SocketAddr) -> bool {
        self.disconnect_requests
            .lock()
            .map(|requests| requests.contains(&addr))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub fn register(&self, addr: SocketAddr, kind: PeerKind) -> u64 {
        self.register_internal(addr, None, kind, false, TransportVersion::V1, None)
    }

    pub fn register_with_host(
        &self,
        addr: SocketAddr,
        remote_host: Option<String>,
        kind: PeerKind,
        transport_protocol: TransportVersion,
        v2_session_id: Option<String>,
    ) -> u64 {
        self.register_internal(
            addr,
            remote_host,
            kind,
            false,
            transport_protocol,
            v2_session_id,
        )
    }

    pub fn register_inbound(
        &self,
        addr: SocketAddr,
        kind: PeerKind,
        transport_protocol: TransportVersion,
        v2_session_id: Option<String>,
    ) -> u64 {
        self.register_internal(addr, None, kind, true, transport_protocol, v2_session_id)
    }

    #[cfg(test)]
    pub fn update_transport(
        &self,
        id: u64,
        transport_protocol: TransportVersion,
        v2_session_id: Option<String>,
    ) {
        if let Ok(mut peers) = self.peers.lock() {
            if let Some(entry) = peers.get_mut(&id) {
                entry.transport_protocol = transport_protocol;
                entry.v2_session_id = v2_session_id;
            }
        }
    }

    pub fn update_version(
        &self,
        id: u64,
        version: i32,
        services: u64,
        user_agent: String,
        start_height: i32,
    ) {
        if let Ok(mut peers) = self.peers.lock() {
            if let Some(entry) = peers.get_mut(&id) {
                entry.version = version;
                entry.services = services;
                entry.user_agent = user_agent;
                entry.start_height = start_height;
            }
        }
    }

    pub fn note_send(&self, id: u64, bytes: usize) {
        let now = SystemTime::now();
        if let Ok(mut peers) = self.peers.lock() {
            if let Some(entry) = peers.get_mut(&id) {
                entry.last_send = now;
                entry.bytes_sent = entry.bytes_sent.saturating_add(bytes as u64);
            }
        }
    }

    pub fn note_recv(&self, id: u64, bytes: usize) {
        let now = SystemTime::now();
        if let Ok(mut peers) = self.peers.lock() {
            if let Some(entry) = peers.get_mut(&id) {
                entry.last_recv = now;
                entry.bytes_recv = entry.bytes_recv.saturating_add(bytes as u64);
            }
        }
    }

    pub fn remove(&self, id: u64) {
        let (addr, still_connected) = match self.peers.lock() {
            Ok(mut peers) => {
                let Some(entry) = peers.remove(&id) else {
                    return;
                };
                let addr = entry.addr;
                let still_connected = peers.values().any(|peer| peer.addr == addr);
                (addr, still_connected)
            }
            Err(_) => return,
        };

        if !still_connected {
            if let Ok(mut requests) = self.disconnect_requests.lock() {
                requests.remove(&addr);
            }
        }
    }

    pub fn count(&self) -> usize {
        self.peers.lock().map(|peers| peers.len()).unwrap_or(0)
    }

    pub fn transport_summary(&self) -> PeerTransportSummary {
        let Ok(peers) = self.peers.lock() else {
            return PeerTransportSummary::default();
        };
        let mut v2 = 0usize;
        for entry in peers.values() {
            if entry.transport_protocol == TransportVersion::V2 {
                v2 += 1;
            }
        }
        let total = peers.len();
        PeerTransportSummary {
            total,
            v1: total.saturating_sub(v2),
            v2,
        }
    }

    pub fn snapshot(&self) -> Vec<PeerInfoSnapshot> {
        let peers = match self.peers.lock() {
            Ok(peers) => peers,
            Err(_) => return Vec::new(),
        };
        peers
            .values()
            .cloned()
            .map(|entry| PeerInfoSnapshot {
                addr: entry.addr,
                remote_host: entry.remote_host,
                kind: entry.kind,
                inbound: entry.inbound,
                version: entry.version,
                services: entry.services,
                user_agent: entry.user_agent,
                start_height: entry.start_height,
                connected_since: entry.connected_since,
                last_send: entry.last_send,
                last_recv: entry.last_recv,
                bytes_sent: entry.bytes_sent,
                bytes_recv: entry.bytes_recv,
                transport_protocol: entry.transport_protocol,
                v2_session_id: entry.v2_session_id,
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct NetTotalsSnapshot {
    pub bytes_recv: u64,
    pub bytes_sent: u64,
    pub connections: usize,
}

#[derive(Debug, Default)]
pub struct NetTotals {
    bytes_recv: AtomicU64,
    bytes_sent: AtomicU64,
    connections: AtomicUsize,
}

impl NetTotals {
    pub fn add_recv(&self, bytes: usize) {
        self.bytes_recv.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn add_sent(&self, bytes: usize) {
        self.bytes_sent.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn inc_connections(&self) {
        self.connections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn dec_connections(&self) {
        let mut current = self.connections.load(Ordering::Relaxed);
        while let Err(next) = self.connections.compare_exchange_weak(
            current,
            current.saturating_sub(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            current = next;
        }
    }

    pub fn snapshot(&self) -> NetTotalsSnapshot {
        NetTotalsSnapshot {
            bytes_recv: self.bytes_recv.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            connections: self.connections.load(Ordering::Relaxed),
        }
    }
}

pub struct Peer {
    transport: P2pTransport,
    magic: [u8; 4],
    remote_height: i32,
    remote_version: i32,
    remote_services: u64,
    remote_user_agent: String,
    observed_local_ip: Option<IpAddr>,
    handshake_rtt_ms: u32,
    peer_wants_addrv2: bool,
    via_proxy: bool,
    kind: PeerKind,
    addr: SocketAddr,
    remote_host: Option<String>,
    registry_id: u64,
    registry: Arc<PeerRegistry>,
    net_totals: Arc<NetTotals>,
}

/// Validates a 56-character lowercase RFC 4648 base32 (`a-z`, `2-7`) Tor v3 `.onion`
/// endpoint with an optional `:port` suffix.
pub fn parse_onion_v3_endpoint(raw: &str, default_port: u16) -> Option<(String, u16)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('[') {
        return None;
    }
    let (host_part, port) = match trimmed.split_once(':') {
        Some((h, p)) => {
            if p.is_empty() || p.contains(':') || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let parsed_port = p.parse::<u16>().ok()?;
            (h, parsed_port)
        }
        None => (trimmed, default_port),
    };
    if port == 0 {
        return None;
    }
    let label = host_part.strip_suffix(".onion")?;
    if label.len() != 56 {
        return None;
    }
    if !label
        .bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7'))
    {
        return None;
    }
    Some((host_part.to_string(), port))
}

/// Returns `true` only if `ip` is globally routable (excludes unspecified, loopback,
/// RFC 1918 private, link-local, multicast, broadcast, RFC 5737/3849 documentation,
/// RFC 6598 CGNAT, RFC 4193 IPv6 ULA, benchmarking, and reserved ranges).
pub fn is_globally_routable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(a == 0
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || (a == 100 && (b & 0xc0) == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_globally_routable_ip(IpAddr::V4(v4));
            }
            let segs = v6.segments();
            if (segs[0] & 0xe000) != 0x2000 {
                return false;
            }
            if segs[0] == 0x2001 && segs[1] == 0x0db8 {
                return false;
            }
            if segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0x0000 {
                return false;
            }
            if segs[0] == 0x2001 && ((segs[1] & 0xfff0) == 0x0010 || (segs[1] & 0xfff0) == 0x0020) {
                return false;
            }
            true
        }
    }
}

/// Derives a deterministic, unique OnionCat-style IPv6 ULA (`fd87:d87e:eb43::/48`) placeholder
/// `SocketAddr` for a `.onion` v3 host so `PeerRegistry` and peer deduplication sets remain
/// collision-free without exposing a routable IP.
fn synthetic_onion_socket_addr(onion_host: &str, port: u16) -> SocketAddr {
    let digest = sha256d(onion_host.as_bytes());
    let mut octets = [0u8; 16];
    octets[0..6].copy_from_slice(&[0xfd, 0x87, 0xd8, 0x7e, 0xeb, 0x43]);
    octets[6..16].copy_from_slice(&digest[..10]);
    SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port)
}

/// Strips C0/C1 control characters and Unicode BiDi override/embedding characters so untrusted
/// peer/network text (user agents, log lines, relay messages) cannot inject terminal escape
/// sequences or spoof displayed ordering.
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_unsafe_terminal_char(ch) {
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn is_unsafe_terminal_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        )
}

fn socks5_isolation_mode() -> crate::socks5::StreamIsolationMode {
    if crate::configured_p2p_proxy_is_tor() {
        crate::socks5::StreamIsolationMode::RequireRfc1929
    } else {
        crate::socks5::StreamIsolationMode::PreferRfc1929WithWarning
    }
}

async fn open_outbound_tcp(
    addr: SocketAddr,
    proxy: Option<SocketAddr>,
) -> Result<(TcpStream, bool), String> {
    match proxy {
        Some(proxy_addr) => Ok((
            crate::socks5::connect_via_socks5_addr_with_isolation(
                proxy_addr,
                addr,
                Duration::from_secs(SOCKS5_CONNECT_TIMEOUT_SECS),
                socks5_isolation_mode(),
            )
            .await?,
            true,
        )),
        None => Ok((
            TcpStream::connect(addr)
                .await
                .map_err(|err| err.to_string())?,
            false,
        )),
    }
}

impl Peer {
    #[allow(clippy::too_many_arguments)]
    fn from_outbound_transport(
        transport: P2pTransport,
        addr: SocketAddr,
        remote_host: Option<String>,
        via_proxy: bool,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Self {
        transport.set_nodelay(true);
        let protocol = transport.protocol_version();
        let session_prefix = transport.session_id_prefix();
        if protocol == TransportVersion::V2 {
            registry.clear_peer_v1_only(addr);
            registry.note_peer_v2_capable(addr);
        }
        net_totals.inc_connections();
        let registry_id =
            registry.register_with_host(addr, remote_host.clone(), kind, protocol, session_prefix);
        Self {
            transport,
            magic,
            remote_height: -1,
            remote_version: 0,
            remote_services: 0,
            remote_user_agent: String::new(),
            observed_local_ip: None,
            handshake_rtt_ms: 0,
            peer_wants_addrv2: false,
            via_proxy,
            kind,
            addr,
            remote_host,
            registry_id,
            registry,
            net_totals,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn from_inbound_transport(
        transport: P2pTransport,
        addr: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Self {
        transport.set_nodelay(true);
        let protocol = transport.protocol_version();
        let session_prefix = transport.session_id_prefix();
        net_totals.inc_connections();
        let registry_id = registry.register_inbound(addr, kind, protocol, session_prefix);
        Self {
            transport,
            magic,
            remote_height: -1,
            remote_version: 0,
            remote_services: 0,
            remote_user_agent: String::new(),
            observed_local_ip: None,
            handshake_rtt_ms: 0,
            peer_wants_addrv2: false,
            via_proxy: false,
            kind,
            addr,
            remote_host: None,
            registry_id,
            registry,
            net_totals,
        }
    }

    #[cfg(test)]
    pub async fn connect(
        addr: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Result<Self, String> {
        Self::connect_with_proxy(addr, None, magic, kind, registry, net_totals).await
    }

    #[cfg(test)]
    pub async fn connect_with_proxy(
        addr: SocketAddr,
        proxy: Option<SocketAddr>,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Result<Self, String> {
        Self::connect_with_transport(
            addr,
            proxy,
            magic,
            kind,
            registry,
            net_totals,
            TransportPreference::V1Only,
        )
        .await
    }

    /// Connects to an outbound peer (directly or via SOCKS5/Tor proxy) using the requested
    /// Flux v2 transport preference. In `V2WithV1Fallback` mode, if the v2 handshake fails
    /// cleanly because the remote peer is legacy v1 (e.g. C++ `fluxd`), marks the peer as
    /// v1-only in `registry` and immediately reconnects in v1 cleartext without banning or
    /// penalizing the peer.
    #[allow(clippy::too_many_arguments)]
    pub async fn connect_with_transport(
        addr: SocketAddr,
        proxy: Option<SocketAddr>,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
        preference: TransportPreference,
    ) -> Result<Self, String> {
        let effective_pref = match preference {
            TransportPreference::V2WithV1Fallback if registry.is_peer_v1_only(addr) => {
                TransportPreference::V1Only
            }
            other => other,
        };
        let (stream, via_proxy) = open_outbound_tcp(addr, proxy).await?;
        let transport = match effective_pref {
            TransportPreference::V1Only => P2pTransport::from_v1(stream),
            TransportPreference::V2Only => {
                let timeout_secs = if via_proxy {
                    V2_STRICT_PROXY_HANDSHAKE_TIMEOUT_SECS
                } else {
                    V2_STRICT_HANDSHAKE_TIMEOUT_SECS
                };
                P2pTransport::connect_v2(stream, magic, Duration::from_secs(timeout_secs))
                    .await
                    .map_err(|err| format!("Flux v2 handshake failed: {err}"))?
            }
            TransportPreference::V2WithV1Fallback => {
                let timeout_secs = if via_proxy {
                    V2_PROXY_HANDSHAKE_TIMEOUT_SECS
                } else {
                    V2_PROBE_TIMEOUT_SECS
                };
                match P2pTransport::connect_v2(stream, magic, Duration::from_secs(timeout_secs))
                    .await
                {
                    Ok(transport) => transport,
                    Err(err) if err.allows_v1_fallback() => {
                        registry.mark_peer_v1_only(addr);
                        log_debug!(
                            "Flux v2 handshake with {addr} fell back to v1 cleartext ({err})"
                        );
                        let (fallback_stream, _) = open_outbound_tcp(addr, proxy).await?;
                        P2pTransport::from_v1(fallback_stream)
                    }
                    Err(err) => return Err(format!("Flux v2 handshake failed: {err}")),
                }
            }
        };
        Ok(Self::from_outbound_transport(
            transport, addr, None, via_proxy, magic, kind, registry, net_totals,
        ))
    }

    #[cfg(test)]
    pub async fn connect_onion(
        onion_host: &str,
        port: u16,
        proxy: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Result<Self, String> {
        Self::connect_onion_with_transport(
            onion_host,
            port,
            proxy,
            magic,
            kind,
            registry,
            net_totals,
            TransportPreference::V1Only,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn connect_onion_with_transport(
        onion_host: &str,
        port: u16,
        proxy: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
        preference: TransportPreference,
    ) -> Result<Self, String> {
        let (host, effective_port) = parse_onion_v3_endpoint(onion_host, port)
            .ok_or_else(|| format!("invalid .onion v3 endpoint '{onion_host}'"))?;
        let synthetic_addr = synthetic_onion_socket_addr(&host, effective_port);
        let display_host = format!("{host}:{effective_port}");
        let effective_pref = match preference {
            TransportPreference::V2WithV1Fallback if registry.is_peer_v1_only(synthetic_addr) => {
                TransportPreference::V1Only
            }
            other => other,
        };

        let stream = crate::socks5::connect_via_socks5_host_with_isolation(
            proxy,
            &host,
            effective_port,
            Duration::from_secs(SOCKS5_CONNECT_TIMEOUT_SECS),
            socks5_isolation_mode(),
        )
        .await?;
        let transport = match effective_pref {
            TransportPreference::V1Only => P2pTransport::from_v1(stream),
            TransportPreference::V2Only => P2pTransport::connect_v2(
                stream,
                magic,
                Duration::from_secs(V2_STRICT_PROXY_HANDSHAKE_TIMEOUT_SECS),
            )
            .await
            .map_err(|err| format!("Flux v2 handshake failed: {err}"))?,
            TransportPreference::V2WithV1Fallback => {
                match P2pTransport::connect_v2(
                    stream,
                    magic,
                    Duration::from_secs(V2_PROXY_HANDSHAKE_TIMEOUT_SECS),
                )
                .await
                {
                    Ok(transport) => transport,
                    Err(err) if err.allows_v1_fallback() => {
                        registry.mark_peer_v1_only(synthetic_addr);
                        log_debug!(
                            "Flux v2 handshake with {display_host} fell back to v1 cleartext ({err})"
                        );
                        let fallback_stream =
                            crate::socks5::connect_via_socks5_host_with_isolation(
                                proxy,
                                &host,
                                effective_port,
                                Duration::from_secs(SOCKS5_CONNECT_TIMEOUT_SECS),
                                socks5_isolation_mode(),
                            )
                            .await?;
                        P2pTransport::from_v1(fallback_stream)
                    }
                    Err(err) => return Err(format!("Flux v2 handshake failed: {err}")),
                }
            }
        };
        Ok(Self::from_outbound_transport(
            transport,
            synthetic_addr,
            Some(display_host),
            true,
            magic,
            kind,
            registry,
            net_totals,
        ))
    }

    #[cfg(test)]
    pub fn from_inbound(
        stream: TcpStream,
        addr: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Self {
        Self::from_inbound_transport(
            P2pTransport::from_v1(stream),
            addr,
            magic,
            kind,
            registry,
            net_totals,
        )
    }

    /// Accepts an inbound TCP connection, automatically detecting v1 cleartext (network magic)
    /// vs Flux v2 encrypted handshake.
    #[allow(clippy::too_many_arguments)]
    pub async fn accept_inbound(
        stream: TcpStream,
        addr: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
        v2_enabled: bool,
        v2_only: bool,
        handshake_timeout: Duration,
    ) -> Result<Self, String> {
        let transport =
            P2pTransport::accept(stream, magic, v2_enabled, v2_only, handshake_timeout).await?;
        Ok(Self::from_inbound_transport(
            transport, addr, magic, kind, registry, net_totals,
        ))
    }

    pub async fn send_message(&mut self, command: &str, payload: &[u8]) -> Result<(), String> {
        let wire_len = self
            .transport
            .write_message(self.magic, command, payload)
            .await?;
        self.net_totals.add_sent(wire_len);
        self.registry.note_send(self.registry_id, wire_len);
        Ok(())
    }

    #[cfg(test)]
    pub async fn send_decoy(&mut self, payload: &[u8]) -> Result<(), String> {
        let wire_len = self.transport.write_decoy(payload).await?;
        self.net_totals.add_sent(wire_len);
        self.registry.note_send(self.registry_id, wire_len);
        Ok(())
    }

    /// Cancel-safe P2P frame reader backed by `P2pTransport` (v1 cleartext or Flux v2).
    /// Dropping the returned future mid-frame (e.g. inside `tokio::select!` or `timeout`)
    /// preserves any partial bytes already read from the TCP stream without desyncing v2 ciphers.
    pub async fn read_message(&mut self) -> Result<(String, Vec<u8>), String> {
        let (command, payload, _) = self.read_message_counted().await?;
        Ok((command, payload))
    }

    /// Reads the next P2P frame and returns `(command, payload, wire_bytes)`, where `wire_bytes`
    /// includes transport framing and any preceding Flux v2 decoy packets consumed on the wire.
    pub async fn read_message_counted(&mut self) -> Result<(String, Vec<u8>, usize), String> {
        self.read_message_with_cap_counted(MAX_PAYLOAD_SIZE).await
    }

    async fn read_message_with_cap(
        &mut self,
        max_payload: usize,
    ) -> Result<(String, Vec<u8>), String> {
        let (command, payload, _) = self.read_message_with_cap_counted(max_payload).await?;
        Ok((command, payload))
    }

    async fn read_message_with_cap_counted(
        &mut self,
        max_payload: usize,
    ) -> Result<(String, Vec<u8>, usize), String> {
        let (command, payload, wire_len) = self
            .transport
            .read_message_counted(self.magic, max_payload)
            .await?;
        self.net_totals.add_recv(wire_len);
        self.registry.note_recv(self.registry_id, wire_len);
        Ok((command, payload, wire_len))
    }

    pub async fn handshake(&mut self, start_height: i32) -> Result<(), String> {
        let handshake_start = Instant::now();
        let relay = matches!(self.kind, PeerKind::Relay);
        let local_nonce = self.registry.generate_local_nonce();
        let payload = build_version_payload_with_nonce(
            start_height,
            relay,
            self.registry.local_services(),
            local_nonce,
        );
        self.send_message("version", &payload).await?;

        let deadline = Instant::now() + Duration::from_secs(HANDSHAKE_READ_TIMEOUT_SECS);
        let mut got_verack = false;
        let mut got_version = false;
        while !(got_verack && got_version) {
            let (command, payload) = timeout_at(
                deadline,
                self.read_message_with_cap(MAX_HANDSHAKE_PAYLOAD_SIZE),
            )
            .await
            .map_err(|_| "peer handshake timed out".to_string())??;
            match command.as_str() {
                "version" => {
                    if got_version {
                        return Err("duplicate version message".to_string());
                    }
                    let info = parse_version(&payload)
                        .map_err(|err| format!("invalid version payload: {err}"))?;
                    if info.nonce != 0
                        && (info.nonce == local_nonce || self.registry.is_local_nonce(info.nonce))
                    {
                        return Err("self-connection detected (matching version nonce)".to_string());
                    }
                    if info.version < MIN_PEER_PROTO_VERSION {
                        return Err(format!(
                            "peer protocol version {} below minimum {}",
                            info.version, MIN_PEER_PROTO_VERSION
                        ));
                    }
                    self.remote_height = info.start_height;
                    self.remote_version = info.version;
                    self.remote_services = info.services;
                    self.remote_user_agent = info.user_agent;
                    self.observed_local_ip = info.addr_recv_ip;
                    self.registry.update_version(
                        self.registry_id,
                        self.remote_version,
                        self.remote_services,
                        self.remote_user_agent.clone(),
                        self.remote_height,
                    );
                    if (self.remote_services & NODE_FLUX_V2) != 0 {
                        self.registry.note_peer_v2_capable(self.addr);
                    }
                    got_version = true;
                    // BIP 155: advertise `addrv2` support after receiving `version` and before `verack`.
                    let _ = self.send_message("sendaddrv2", &[]).await;
                    self.send_message("verack", &[]).await?;
                }
                "sendaddrv2" => {
                    self.peer_wants_addrv2 = true;
                }
                "verack" => {
                    got_verack = true;
                }
                "ping" => {
                    self.send_message("pong", &payload).await?;
                }
                _ => {}
            }
        }
        self.handshake_rtt_ms = handshake_start
            .elapsed()
            .as_millis()
            .min(u128::from(u32::MAX)) as u32;
        if self.remote_version >= SENDHEADERS_VERSION {
            let _ = self.send_sendheaders().await;
            let _ = self.send_sendcmpct(false, 1).await;
        }
        Ok(())
    }

    pub fn take_disconnect_request(&self) -> bool {
        self.registry.take_disconnect_request(self.addr)
    }

    pub fn transport_protocol(&self) -> TransportVersion {
        self.transport.protocol_version()
    }

    #[cfg(test)]
    pub fn v2_session_id(&self) -> Option<[u8; 32]> {
        self.transport.session_id()
    }

    pub fn v2_session_id_prefix(&self) -> Option<String> {
        self.transport.session_id_prefix()
    }

    pub fn note_peer_v2_capable(&self, addr: SocketAddr) {
        self.registry.note_peer_v2_capable(addr);
    }

    pub fn remote_height(&self) -> i32 {
        self.remote_height
    }

    pub fn bump_remote_height(&mut self, height: i32) {
        self.remote_height = self.remote_height.max(height);
    }

    pub fn remote_version(&self) -> i32 {
        self.remote_version
    }

    pub fn remote_services(&self) -> u64 {
        self.remote_services
    }

    pub fn handshake_rtt_ms(&self) -> u32 {
        self.handshake_rtt_ms
    }

    pub fn wants_addrv2(&self) -> bool {
        self.peer_wants_addrv2
    }

    pub fn local_services(&self) -> u64 {
        self.registry.local_services()
    }

    pub fn remote_user_agent(&self) -> &str {
        &self.remote_user_agent
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[cfg(test)]
    pub fn remote_host(&self) -> Option<&str> {
        self.remote_host.as_deref()
    }

    pub fn display_addr(&self) -> String {
        self.remote_host
            .clone()
            .unwrap_or_else(|| self.addr.to_string())
    }

    /// Returns our local IP as reported by this peer in `version.addr_recv`, only when
    /// connected directly (not via SOCKS5/Tor proxy) and globally routable.
    pub fn observed_local_ip(&self) -> Option<IpAddr> {
        if self.via_proxy {
            return None;
        }
        self.observed_local_ip
            .filter(|ip| is_globally_routable_ip(*ip))
    }

    /// Advertises our listening `(ip, port)` and service flags to this peer using a
    /// single-entry `addrv2` (BIP 155) if negotiated, or legacy `addr` otherwise.
    pub async fn send_self_addr(
        &mut self,
        ip: IpAddr,
        port: u16,
        services: u64,
    ) -> Result<(), String> {
        if port == 0 {
            return Err("cannot advertise self address with port 0".to_string());
        }
        if ip.is_unspecified() {
            return Err("cannot advertise unspecified self IP".to_string());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs().min(u64::from(u32::MAX)) as u32)
            .unwrap_or(0);
        if self.peer_wants_addrv2 {
            let payload = build_single_addrv2_payload(ip, port, services, now);
            self.send_message("addrv2", &payload).await
        } else {
            let payload = build_single_addr_payload(ip, port, services, now);
            self.send_message("addr", &payload).await
        }
    }

    /// Advertises our listening Tor v3 hidden service (`network_id = 0x04`, 32-byte Ed25519 pubkey)
    /// to an `addrv2`-capable peer (BIP 155). Refuses legacy non-`addrv2` peers so `.onion`
    /// addresses are never leaked onto clearnet `addr` v1.
    pub async fn send_self_onion_addr(
        &mut self,
        pubkey: &[u8; 32],
        port: u16,
        services: u64,
    ) -> Result<(), String> {
        if !self.peer_wants_addrv2 {
            return Err("peer does not support BIP 155 addrv2".to_string());
        }
        if port == 0 {
            return Err("cannot advertise self .onion address with port 0".to_string());
        }
        if *pubkey == [0u8; 32] {
            return Err("cannot advertise all-zero Tor v3 pubkey".to_string());
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs().min(u64::from(u32::MAX)) as u32)
            .unwrap_or(0);
        let payload = build_single_tor_v3_addrv2_payload(pubkey, port, services, now);
        self.send_message("addrv2", &payload).await
    }

    pub async fn send_getheaders(
        &mut self,
        locator: &[fluxd_consensus::Hash256],
    ) -> Result<(), String> {
        let payload = build_getheaders_payload(locator);
        self.send_message("getheaders", &payload).await
    }

    pub async fn send_getdata_blocks(
        &mut self,
        hashes: &[fluxd_consensus::Hash256],
    ) -> Result<(), String> {
        let payload = build_getdata_payload(hashes, MSG_BLOCK);
        self.send_message("getdata", &payload).await
    }

    pub async fn send_getdata_cmpct_blocks(
        &mut self,
        hashes: &[fluxd_consensus::Hash256],
    ) -> Result<(), String> {
        let payload = build_getdata_payload(hashes, MSG_CMPCT_BLOCK);
        self.send_message("getdata", &payload).await
    }

    pub async fn send_getblocktxn(&mut self, req: &BlockTransactionsRequest) -> Result<(), String> {
        let payload = build_getblocktxn_payload(req);
        self.send_message("getblocktxn", &payload).await
    }

    #[allow(dead_code)]
    pub async fn send_headers(&mut self, headers: &[BlockHeader]) -> Result<(), String> {
        let encoded: Vec<Vec<u8>> = headers.iter().map(|h| h.consensus_encode()).collect();
        let payload = build_headers_payload(&encoded);
        self.send_message("headers", &payload).await
    }

    #[allow(dead_code)]
    pub async fn send_inv_blocks(
        &mut self,
        hashes: &[fluxd_consensus::Hash256],
    ) -> Result<(), String> {
        let payload = build_inv_payload(hashes, MSG_BLOCK);
        self.send_message("inv", &payload).await
    }

    #[allow(dead_code)]
    pub async fn send_getdata_txs(
        &mut self,
        hashes: &[fluxd_consensus::Hash256],
    ) -> Result<(), String> {
        let payload = build_getdata_payload(hashes, MSG_TX);
        self.send_message("getdata", &payload).await
    }

    pub async fn send_getaddr(&mut self) -> Result<(), String> {
        self.send_message("getaddr", &[]).await
    }

    pub async fn send_mempool(&mut self) -> Result<(), String> {
        self.send_message("mempool", &[]).await
    }

    #[allow(dead_code)]
    pub async fn send_inv_tx(&mut self, hashes: &[fluxd_consensus::Hash256]) -> Result<(), String> {
        let payload = build_inv_payload(hashes, MSG_TX);
        self.send_message("inv", &payload).await
    }

    pub async fn send_feefilter(&mut self, fee_rate_per_kb: i64) -> Result<(), String> {
        let payload = build_feefilter_payload(fee_rate_per_kb);
        self.send_message("feefilter", &payload).await
    }

    #[allow(dead_code)]
    pub async fn send_ping(&mut self, nonce: u64) -> Result<(), String> {
        self.send_message("ping", &nonce.to_le_bytes()).await
    }

    pub async fn send_sendheaders(&mut self) -> Result<(), String> {
        self.send_message("sendheaders", &[]).await
    }

    pub async fn send_sendcmpct(
        &mut self,
        high_bandwidth: bool,
        version: u64,
    ) -> Result<(), String> {
        let payload = build_sendcmpct_payload(high_bandwidth, version);
        self.send_message("sendcmpct", &payload).await
    }

    #[cfg(test)]
    pub async fn send_getcfilters(&mut self, req: &GetCFilters) -> Result<(), String> {
        let payload = build_getcfilters_payload(req);
        self.send_message("getcfilters", &payload).await
    }

    #[cfg(test)]
    pub async fn send_getcfheaders(&mut self, req: &GetCFHeaders) -> Result<(), String> {
        let payload = build_getcfheaders_payload(req);
        self.send_message("getcfheaders", &payload).await
    }

    #[cfg(test)]
    pub async fn send_getcfcheckpt(&mut self, req: &GetCFCheckpt) -> Result<(), String> {
        let payload = build_getcfcheckpt_payload(req);
        self.send_message("getcfcheckpt", &payload).await
    }
}

/// BIP 157 `getcfilters` request payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetCFilters {
    pub filter_type: u8,
    pub start_height: u32,
    pub stop_hash: fluxd_consensus::Hash256,
}

/// BIP 157 `cfilter` response payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CFilter {
    pub filter_type: u8,
    pub block_hash: fluxd_consensus::Hash256,
    pub filter: Vec<u8>,
}

/// BIP 157 `getcfheaders` request payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetCFHeaders {
    pub filter_type: u8,
    pub start_height: u32,
    pub stop_hash: fluxd_consensus::Hash256,
}

/// BIP 157 `cfheaders` response payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CFHeaders {
    pub filter_type: u8,
    pub stop_hash: fluxd_consensus::Hash256,
    pub prev_filter_header: fluxd_consensus::Hash256,
    pub filter_hashes: Vec<fluxd_consensus::Hash256>,
}

/// BIP 157 `getcfcheckpt` request payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetCFCheckpt {
    pub filter_type: u8,
    pub stop_hash: fluxd_consensus::Hash256,
}

/// BIP 157 `cfcheckpt` response payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CFCheckpt {
    pub filter_type: u8,
    pub stop_hash: fluxd_consensus::Hash256,
    pub filter_headers: Vec<fluxd_consensus::Hash256>,
}

#[allow(dead_code)]
pub fn build_getcfilters_payload(msg: &GetCFilters) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(37);
    encoder.write_u8(msg.filter_type);
    encoder.write_u32_le(msg.start_height);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.into_inner()
}

pub fn parse_getcfilters(payload: &[u8]) -> Result<GetCFilters, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let start_height = decoder.read_u32_le().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getcfilters payload".to_string());
    }
    Ok(GetCFilters {
        filter_type,
        start_height,
        stop_hash,
    })
}

pub fn build_cfilter_payload(msg: &CFilter) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(38 + msg.filter.len());
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.block_hash);
    encoder.write_varint(msg.filter.len() as u64);
    encoder.write_bytes(&msg.filter);
    encoder.into_inner()
}

#[allow(dead_code)]
pub fn parse_cfilter(payload: &[u8]) -> Result<CFilter, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let block_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let filter_len = decoder.read_varint().map_err(|err| err.to_string())?;
    let filter_len =
        usize::try_from(filter_len).map_err(|_| "cfilter length overflow".to_string())?;
    if filter_len > MAX_PAYLOAD_SIZE {
        return Err("cfilter payload too large".to_string());
    }
    let filter = decoder
        .read_bytes(filter_len)
        .map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in cfilter payload".to_string());
    }
    Ok(CFilter {
        filter_type,
        block_hash,
        filter,
    })
}

#[allow(dead_code)]
pub fn build_getcfheaders_payload(msg: &GetCFHeaders) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(37);
    encoder.write_u8(msg.filter_type);
    encoder.write_u32_le(msg.start_height);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.into_inner()
}

pub fn parse_getcfheaders(payload: &[u8]) -> Result<GetCFHeaders, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let start_height = decoder.read_u32_le().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getcfheaders payload".to_string());
    }
    Ok(GetCFHeaders {
        filter_type,
        start_height,
        stop_hash,
    })
}

pub fn build_cfheaders_payload(msg: &CFHeaders) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(74 + msg.filter_hashes.len().saturating_mul(32));
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.write_hash_le(&msg.prev_filter_header);
    encoder.write_varint(msg.filter_hashes.len() as u64);
    for hash in &msg.filter_hashes {
        encoder.write_hash_le(hash);
    }
    encoder.into_inner()
}

#[allow(dead_code)]
pub fn parse_cfheaders(payload: &[u8]) -> Result<CFHeaders, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let prev_filter_header = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "cfheaders count overflow".to_string())?;
    if count > BIP157_MAX_CFHEADERS_RANGE as usize {
        return Err("cfheaders count exceeds BIP 157 limit".to_string());
    }
    let mut filter_hashes = Vec::with_capacity(decoder.bounded_capacity(count, 32));
    for _ in 0..count {
        filter_hashes.push(decoder.read_hash_le().map_err(|err| err.to_string())?);
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in cfheaders payload".to_string());
    }
    Ok(CFHeaders {
        filter_type,
        stop_hash,
        prev_filter_header,
        filter_hashes,
    })
}

#[allow(dead_code)]
pub fn build_getcfcheckpt_payload(msg: &GetCFCheckpt) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(33);
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.into_inner()
}

pub fn parse_getcfcheckpt(payload: &[u8]) -> Result<GetCFCheckpt, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getcfcheckpt payload".to_string());
    }
    Ok(GetCFCheckpt {
        filter_type,
        stop_hash,
    })
}

pub fn build_cfcheckpt_payload(msg: &CFCheckpt) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(42 + msg.filter_headers.len().saturating_mul(32));
    encoder.write_u8(msg.filter_type);
    encoder.write_hash_le(&msg.stop_hash);
    encoder.write_varint(msg.filter_headers.len() as u64);
    for header in &msg.filter_headers {
        encoder.write_hash_le(header);
    }
    encoder.into_inner()
}

#[allow(dead_code)]
pub fn parse_cfcheckpt(payload: &[u8]) -> Result<CFCheckpt, String> {
    let mut decoder = Decoder::new(payload);
    let filter_type = decoder.read_u8().map_err(|err| err.to_string())?;
    let stop_hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "cfcheckpt count overflow".to_string())?;
    if count > MAX_CFCHECKPT_HEADERS {
        return Err("cfcheckpt count too large".to_string());
    }
    let mut filter_headers = Vec::with_capacity(decoder.bounded_capacity(count, 32));
    for _ in 0..count {
        filter_headers.push(decoder.read_hash_le().map_err(|err| err.to_string())?);
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in cfcheckpt payload".to_string());
    }
    Ok(CFCheckpt {
        filter_type,
        stop_hash,
        filter_headers,
    })
}

pub fn build_sendcmpct_payload(high_bandwidth: bool, version: u64) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_u8(u8::from(high_bandwidth));
    encoder.write_u64_le(version);
    encoder.into_inner()
}

pub fn parse_sendcmpct(payload: &[u8]) -> Result<(bool, u64), String> {
    let mut decoder = Decoder::new(payload);
    let flag = decoder.read_u8().map_err(|err| err.to_string())? != 0;
    let version = decoder.read_u64_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in sendcmpct payload".to_string());
    }
    Ok((flag, version))
}

pub fn parse_cmpheaders(payload: &[u8]) -> Result<Vec<CompactBlockHeader>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "cmpheaders count too large".to_string())?;
    if count > MAX_CMPHEADERS_RESULTS {
        return Err("cmpheaders count too large".to_string());
    }
    let mut headers = Vec::with_capacity(decoder.bounded_capacity(count, 108));
    for _ in 0..count {
        let header = CompactBlockHeader::consensus_decode_from(&mut decoder)
            .map_err(|err| err.to_string())?;
        headers.push(header);
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in cmpheaders payload".to_string());
    }
    Ok(headers)
}

pub fn build_cmpheaders_payload(headers: &[CompactBlockHeader]) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(headers.len() as u64);
    for header in headers {
        header.consensus_encode_into(&mut encoder);
    }
    encoder.into_inner()
}

pub fn build_cmpctblock_payload(block: &CompactBlock) -> Result<Vec<u8>, String> {
    block.consensus_encode().map_err(|err| err.to_string())
}

pub fn parse_cmpctblock(payload: &[u8]) -> Result<CompactBlock, String> {
    CompactBlock::consensus_decode(payload).map_err(|err| err.to_string())
}

pub fn build_getblocktxn_payload(req: &BlockTransactionsRequest) -> Vec<u8> {
    req.consensus_encode()
}

pub fn parse_getblocktxn(payload: &[u8]) -> Result<BlockTransactionsRequest, String> {
    BlockTransactionsRequest::consensus_decode(payload).map_err(|err| err.to_string())
}

pub fn build_blocktxn_payload(resp: &BlockTransactions) -> Result<Vec<u8>, String> {
    resp.consensus_encode().map_err(|err| err.to_string())
}

pub fn parse_blocktxn(payload: &[u8]) -> Result<BlockTransactions, String> {
    BlockTransactions::consensus_decode(payload).map_err(|err| err.to_string())
}

pub fn parse_pong_nonce(payload: &[u8]) -> Option<u64> {
    if payload.len() < 8 {
        return None;
    }
    let bytes: [u8; 8] = payload[..8].try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.net_totals.dec_connections();
        self.registry.remove(self.registry_id);
    }
}

pub fn parse_headers(payload: &[u8]) -> Result<Vec<BlockHeader>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "header count too large".to_string())?;
    if count > MAX_HEADERS_RESULTS {
        return Err("header count too large".to_string());
    }
    let mut headers = Vec::with_capacity(decoder.bounded_capacity(count, 141));
    for _ in 0..count {
        let header = BlockHeader::consensus_decode_from(&mut decoder, true)
            .map_err(|err| err.to_string())?;
        let _tx_count = decoder.read_varint().map_err(|err| err.to_string())?;
        headers.push(header);
    }
    Ok(headers)
}

#[derive(Clone, Debug)]
pub struct GetHeadersRequest {
    pub locator: Vec<fluxd_consensus::Hash256>,
    pub stop: fluxd_consensus::Hash256,
}

pub fn parse_getheaders(payload: &[u8]) -> Result<GetHeadersRequest, String> {
    let mut decoder = Decoder::new(payload);
    let _protocol_version = decoder.read_i32_le().map_err(|err| err.to_string())?;
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "locator count too large".to_string())?;
    if count > 128 {
        return Err("locator count too large".to_string());
    }
    let mut locator = Vec::with_capacity(decoder.bounded_capacity(count, 32));
    for _ in 0..count {
        let hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
        locator.push(hash);
    }
    let stop = decoder.read_hash_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in getheaders payload".to_string());
    }
    Ok(GetHeadersRequest { locator, stop })
}

#[cfg(test)]
pub fn parse_addr(payload: &[u8]) -> Result<Vec<SocketAddr>, String> {
    parse_addr_with_services(payload)
        .map(|entries| entries.into_iter().map(|(addr, _)| addr).collect())
}

pub fn parse_addr_with_services(payload: &[u8]) -> Result<Vec<(SocketAddr, u64)>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "addr count too large".to_string())?;
    if count > MAX_ADDR_RESULTS {
        return Err("addr count too large".to_string());
    }
    let mut addrs = Vec::with_capacity(decoder.bounded_capacity(count, 30));
    for _ in 0..count {
        let _time = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let services = decoder.read_u64_le().map_err(|err| err.to_string())?;
        let ip_bytes = decoder.read_fixed::<16>().map_err(|err| err.to_string())?;
        let port_bytes = decoder.read_bytes(2).map_err(|err| err.to_string())?;
        let port = u16::from_be_bytes([port_bytes[0], port_bytes[1]]);
        if port == 0 {
            continue;
        }
        let ip6 = Ipv6Addr::from(ip_bytes);
        let ip = if let Some(ip4) = ip6.to_ipv4_mapped() {
            IpAddr::V4(ip4)
        } else {
            IpAddr::V6(ip6)
        };
        if ip.is_unspecified() || ip.is_loopback() {
            continue;
        }
        addrs.push((SocketAddr::new(ip, port), services));
    }
    Ok(addrs)
}

pub fn build_headers_payload(headers: &[Vec<u8>]) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(headers.len() as u64);
    for header_bytes in headers {
        encoder.write_bytes(header_bytes);
        encoder.write_varint(0);
    }
    encoder.into_inner()
}

pub fn build_addr_entries_payload(addrs: &[(SocketAddr, u64)], now: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(addrs.len() as u64);
    for &(addr, services) in addrs {
        encoder.write_u32_le(now);
        encoder.write_u64_le(if services == 0 {
            NODE_NETWORK
        } else {
            services
        });
        let ip_bytes = match addr.ip() {
            IpAddr::V4(ip4) => {
                let mut out = [0u8; 16];
                out[10] = 0xff;
                out[11] = 0xff;
                out[12..16].copy_from_slice(&ip4.octets());
                out
            }
            IpAddr::V6(ip6) => ip6.octets(),
        };
        encoder.write_bytes(&ip_bytes);
        encoder.write_bytes(&addr.port().to_be_bytes());
    }
    encoder.into_inner()
}

/// BIP 155 network IDs.
const BIP155_NET_IPV4: u8 = 0x01;
const BIP155_NET_IPV6: u8 = 0x02;
const BIP155_NET_TORV2: u8 = 0x03;
const BIP155_NET_TORV3: u8 = 0x04;
const BIP155_NET_I2P: u8 = 0x05;
const BIP155_NET_CJDNS: u8 = 0x06;
const BIP155_MAX_ADDR_LEN: usize = 512;

/// Decoded BIP 155 Tor v3 (`network_id == 0x04`) peer address entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TorV3AddrV2 {
    pub pubkey: [u8; 32],
    pub port: u16,
    pub services: u64,
    pub time: u32,
}

/// Decoded BIP 155 `addrv2` payload split cleanly between clearnet IPv4/IPv6 peers and Tor v3
/// `.onion` peers so clearnet and onion peer books remain strictly isolated.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParsedAddrV2 {
    pub clearnet: Vec<SocketAddr>,
    pub clearnet_with_services: Vec<(SocketAddr, u64)>,
    pub tor_v3: Vec<TorV3AddrV2>,
}

/// Parses a BIP 155 `addrv2` message payload, returning both clearnet IPv4/IPv6 `SocketAddr`s
/// (with their advertised service flags) and validated 32-byte Tor v3 (`network_id == 0x04`)
/// entries while skipping unsupported overlay networks (TorV2/I2P/CJDNS) after length validation
/// per spec.
pub fn parse_addrv2_full(payload: &[u8]) -> Result<ParsedAddrV2, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "addrv2 count too large".to_string())?;
    if count > MAX_ADDR_RESULTS {
        return Err("addrv2 count too large".to_string());
    }
    let cap = decoder.bounded_capacity(count, 10);
    let mut clearnet = Vec::with_capacity(cap);
    let mut clearnet_with_services = Vec::with_capacity(cap);
    let mut tor_v3 = Vec::new();
    for _ in 0..count {
        let time = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let services = decoder.read_varint().map_err(|err| err.to_string())?;
        let net_id = decoder.read_u8().map_err(|err| err.to_string())?;
        let addr_len = decoder.read_varint().map_err(|err| err.to_string())?;
        let addr_len =
            usize::try_from(addr_len).map_err(|_| "addrv2 address length overflow".to_string())?;
        if addr_len > BIP155_MAX_ADDR_LEN {
            return Err("addrv2 address length exceeds BIP 155 limit".to_string());
        }
        let addr_bytes = decoder
            .read_bytes(addr_len)
            .map_err(|err| err.to_string())?;
        let port_bytes = decoder.read_bytes(2).map_err(|err| err.to_string())?;
        let port = u16::from_be_bytes([port_bytes[0], port_bytes[1]]);

        // Enforce BIP 155 known network byte lengths.
        let expected_len = match net_id {
            BIP155_NET_IPV4 => Some(4),
            BIP155_NET_IPV6 => Some(16),
            BIP155_NET_TORV2 => Some(10),
            BIP155_NET_TORV3 => Some(32),
            BIP155_NET_I2P => Some(32),
            BIP155_NET_CJDNS => Some(16),
            _ => None,
        };
        if let Some(expected) = expected_len {
            if addr_len != expected {
                return Err(format!(
                    "addrv2 network {net_id} length mismatch: expected {expected}, got {addr_len}"
                ));
            }
        }
        if port == 0 {
            continue;
        }
        match net_id {
            BIP155_NET_IPV4 => {
                let octets: [u8; 4] = addr_bytes
                    .try_into()
                    .map_err(|_| "invalid ipv4 length".to_string())?;
                let ip = IpAddr::V4(Ipv4Addr::from(octets));
                if !ip.is_unspecified() && !ip.is_loopback() {
                    let sock = SocketAddr::new(ip, port);
                    clearnet.push(sock);
                    clearnet_with_services.push((sock, services));
                }
            }
            BIP155_NET_IPV6 => {
                let octets: [u8; 16] = addr_bytes
                    .try_into()
                    .map_err(|_| "invalid ipv6 length".to_string())?;
                let ip6 = Ipv6Addr::from(octets);
                if ip6.to_ipv4_mapped().is_some() {
                    // BIP 155: IPv4-mapped IPv6 addresses are invalid in addrv2; ignore.
                    continue;
                }
                let ip = IpAddr::V6(ip6);
                if !ip.is_unspecified() && !ip.is_loopback() {
                    let sock = SocketAddr::new(ip, port);
                    clearnet.push(sock);
                    clearnet_with_services.push((sock, services));
                }
            }
            BIP155_NET_TORV3 => {
                let pubkey: [u8; 32] = addr_bytes
                    .try_into()
                    .map_err(|_| "invalid torv3 pubkey length".to_string())?;
                if pubkey == [0u8; 32] {
                    continue;
                }
                tor_v3.push(TorV3AddrV2 {
                    pubkey,
                    port,
                    services,
                    time,
                });
            }
            _ => continue,
        }
    }
    Ok(ParsedAddrV2 {
        clearnet,
        clearnet_with_services,
        tor_v3,
    })
}

/// Parses a BIP 155 `addrv2` message payload, returning routable IPv4/IPv6 `SocketAddr`s
/// while validating and skipping non-IP overlay network entries (Tor/I2P/CJDNS) per spec.
#[cfg(test)]
pub fn parse_addrv2(payload: &[u8]) -> Result<Vec<SocketAddr>, String> {
    parse_addrv2_full(payload).map(|parsed| parsed.clearnet)
}

/// Encodes Tor v3 (`network_id == 0x04`) 32-byte Ed25519 pubkey endpoints into a BIP 155
/// `addrv2` payload.
pub fn build_tor_v3_addrv2_payload(
    entries: &[([u8; 32], u16)],
    services: u64,
    now: u32,
) -> Vec<u8> {
    let valid: Vec<&([u8; 32], u16)> = entries
        .iter()
        .filter(|(pk, port)| *port != 0 && *pk != [0u8; 32])
        .take(MAX_ADDR_RESULTS)
        .collect();
    let mut encoder = Encoder::with_capacity(9 + valid.len().saturating_mul(42));
    encoder.write_varint(valid.len() as u64);
    for (pubkey, port) in valid {
        encoder.write_u32_le(now);
        encoder.write_varint(services);
        encoder.write_u8(BIP155_NET_TORV3);
        encoder.write_varint(32);
        encoder.write_bytes(pubkey);
        encoder.write_bytes(&port.to_be_bytes());
    }
    encoder.into_inner()
}

pub fn build_single_tor_v3_addrv2_payload(
    pubkey: &[u8; 32],
    port: u16,
    services: u64,
    now: u32,
) -> Vec<u8> {
    build_tor_v3_addrv2_payload(&[(*pubkey, port)], services, now)
}

/// Encodes IPv4/IPv6 peer addresses into a BIP 155 `addrv2` payload.
#[cfg(test)]
pub fn build_addrv2_payload(addrs: &[SocketAddr], now: u32) -> Vec<u8> {
    let entries: Vec<(SocketAddr, u64)> = addrs.iter().map(|&addr| (addr, NODE_NETWORK)).collect();
    build_addrv2_entries_payload(&entries, now)
}

/// Encodes `(SocketAddr, services)` entries into a BIP 155 `addrv2` payload.
pub fn build_addrv2_entries_payload(addrs: &[(SocketAddr, u64)], now: u32) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(9 + addrs.len().saturating_mul(26));
    encoder.write_varint(addrs.len() as u64);
    for &(addr, services) in addrs {
        encoder.write_u32_le(now);
        encoder.write_varint(if services == 0 {
            NODE_NETWORK
        } else {
            services
        });
        match addr.ip() {
            IpAddr::V4(ip4) => {
                encoder.write_u8(BIP155_NET_IPV4);
                encoder.write_varint(4);
                encoder.write_bytes(&ip4.octets());
            }
            IpAddr::V6(ip6) => {
                encoder.write_u8(BIP155_NET_IPV6);
                encoder.write_varint(16);
                encoder.write_bytes(&ip6.octets());
            }
        }
        encoder.write_bytes(&addr.port().to_be_bytes());
    }
    encoder.into_inner()
}

fn build_single_addr_payload(ip: IpAddr, port: u16, services: u64, now: u32) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(31);
    encoder.write_varint(1);
    encoder.write_u32_le(now);
    encoder.write_u64_le(services);
    let ip_bytes = match ip {
        IpAddr::V4(ip4) => {
            let mut out = [0u8; 16];
            out[10] = 0xff;
            out[11] = 0xff;
            out[12..16].copy_from_slice(&ip4.octets());
            out
        }
        IpAddr::V6(ip6) => ip6.octets(),
    };
    encoder.write_bytes(&ip_bytes);
    encoder.write_bytes(&port.to_be_bytes());
    encoder.into_inner()
}

fn build_single_addrv2_payload(ip: IpAddr, port: u16, services: u64, now: u32) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(34);
    encoder.write_varint(1);
    encoder.write_u32_le(now);
    encoder.write_varint(services);
    match ip {
        IpAddr::V4(ip4) => {
            encoder.write_u8(BIP155_NET_IPV4);
            encoder.write_varint(4);
            encoder.write_bytes(&ip4.octets());
        }
        IpAddr::V6(ip6) => {
            if let Some(ip4) = ip6.to_ipv4_mapped() {
                encoder.write_u8(BIP155_NET_IPV4);
                encoder.write_varint(4);
                encoder.write_bytes(&ip4.octets());
            } else {
                encoder.write_u8(BIP155_NET_IPV6);
                encoder.write_varint(16);
                encoder.write_bytes(&ip6.octets());
            }
        }
    }
    encoder.write_bytes(&port.to_be_bytes());
    encoder.into_inner()
}

#[derive(Clone, Copy, Debug)]
pub struct InventoryVector {
    pub inv_type: u32,
    pub hash: fluxd_consensus::Hash256,
}

pub fn parse_inv(payload: &[u8]) -> Result<Vec<InventoryVector>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "inv count too large".to_string())?;
    if count > MAX_INV_RESULTS {
        return Err("inv count too large".to_string());
    }
    let mut out = Vec::with_capacity(decoder.bounded_capacity(count, 36));
    for _ in 0..count {
        let inv_type = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let hash = decoder.read_hash_le().map_err(|err| err.to_string())?;
        out.push(InventoryVector { inv_type, hash });
    }
    if !decoder.is_empty() {
        return Err("trailing bytes in inv payload".to_string());
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub struct RejectMessage {
    pub message: String,
    pub code: u8,
    pub reason: String,
    pub data: Option<fluxd_consensus::Hash256>,
}

pub fn parse_reject(payload: &[u8]) -> Result<RejectMessage, String> {
    let mut decoder = Decoder::new(payload);
    let message = decoder.read_var_str().map_err(|err| err.to_string())?;
    let code = decoder.read_u8().map_err(|err| err.to_string())?;
    let reason = decoder.read_var_str().map_err(|err| err.to_string())?;
    let data = match decoder.remaining() {
        0 => None,
        32 => Some(decoder.read_hash_le().map_err(|err| err.to_string())?),
        _ => None,
    };
    Ok(RejectMessage {
        message,
        code,
        reason,
        data,
    })
}

pub fn build_inv_payload(hashes: &[fluxd_consensus::Hash256], inv_type: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(hashes.len() as u64);
    for hash in hashes {
        encoder.write_u32_le(inv_type);
        encoder.write_hash_le(hash);
    }
    encoder.into_inner()
}

pub fn parse_feefilter(payload: &[u8]) -> Result<i64, String> {
    let mut decoder = Decoder::new(payload);
    let raw = decoder.read_u64_le().map_err(|err| err.to_string())?;
    if !decoder.is_empty() {
        return Err("trailing bytes in feefilter payload".to_string());
    }
    let fee = i64::try_from(raw).unwrap_or(i64::MAX);
    Ok(fee.max(0))
}

#[cfg(test)]
fn build_version_payload(start_height: i32, relay: bool, local_services: u64) -> Vec<u8> {
    build_version_payload_with_nonce(start_height, relay, local_services, rand::random())
}

fn build_version_payload_with_nonce(
    start_height: i32,
    relay: bool,
    local_services: u64,
    nonce: u64,
) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_i32_le(PROTOCOL_VERSION);
    encoder.write_u64_le(local_services);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    encoder.write_i64_le(timestamp);
    write_net_addr(&mut encoder, NODE_NETWORK, [0u8; 16], 0);
    write_net_addr(&mut encoder, local_services, [0u8; 16], 0);
    encoder.write_u64_le(nonce);
    encoder.write_var_str(USER_AGENT);
    encoder.write_i32_le(start_height);
    encoder.write_u8(relay as u8);
    encoder.into_inner()
}

fn build_feefilter_payload(fee_rate_per_kb: i64) -> Vec<u8> {
    let fee_rate_per_kb = fee_rate_per_kb.max(0);
    let mut encoder = Encoder::new();
    encoder.write_i64_le(fee_rate_per_kb);
    encoder.into_inner()
}

fn build_getheaders_payload(locator: &[fluxd_consensus::Hash256]) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_i32_le(PROTOCOL_VERSION);
    encoder.write_varint(locator.len() as u64);
    for hash in locator {
        encoder.write_hash_le(hash);
    }
    encoder.write_hash_le(&[0u8; 32]);
    encoder.into_inner()
}

fn build_getdata_payload(hashes: &[fluxd_consensus::Hash256], inv_type: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(hashes.len() as u64);
    for hash in hashes {
        encoder.write_u32_le(inv_type);
        encoder.write_hash_le(hash);
    }
    encoder.into_inner()
}

fn write_net_addr(encoder: &mut Encoder, services: u64, ip: [u8; 16], port: u16) {
    encoder.write_u64_le(services);
    encoder.write_bytes(&ip);
    encoder.write_bytes(&port.to_be_bytes());
}

struct VersionInfo {
    version: i32,
    services: u64,
    nonce: u64,
    user_agent: String,
    start_height: i32,
    addr_recv_ip: Option<IpAddr>,
}

fn parse_version(payload: &[u8]) -> Result<VersionInfo, String> {
    let mut decoder = Decoder::new(payload);
    let version = decoder.read_i32_le().map_err(|err| err.to_string())?;
    let services = decoder.read_u64_le().map_err(|err| err.to_string())?;
    let _timestamp = decoder.read_i64_le().map_err(|err| err.to_string())?;
    let addr_recv_ip = read_net_addr(&mut decoder)?.filter(|ip| is_globally_routable_ip(*ip));
    let _addr_from_ip = read_net_addr(&mut decoder)?;
    let nonce = decoder.read_u64_le().map_err(|err| err.to_string())?;
    let ua_len = decoder.read_varint().map_err(|err| err.to_string())?;
    let ua_len = usize::try_from(ua_len).map_err(|_| "user agent length overflow".to_string())?;
    if ua_len > MAX_SUBVERSION_LENGTH {
        return Err(format!(
            "user agent length {} exceeds maximum {}",
            ua_len, MAX_SUBVERSION_LENGTH
        ));
    }
    let ua_bytes = decoder.read_bytes(ua_len).map_err(|err| err.to_string())?;
    let raw_user_agent = String::from_utf8(ua_bytes).map_err(|err| err.to_string())?;
    let user_agent = sanitize_terminal_text(&raw_user_agent);
    let start_height = decoder.read_i32_le().map_err(|err| err.to_string())?;
    Ok(VersionInfo {
        version,
        services,
        nonce,
        user_agent,
        start_height,
        addr_recv_ip,
    })
}

fn read_net_addr(decoder: &mut Decoder) -> Result<Option<IpAddr>, String> {
    let _services = decoder.read_u64_le().map_err(|err| err.to_string())?;
    let ip_bytes = decoder.read_fixed::<16>().map_err(|err| err.to_string())?;
    let _port = decoder.read_bytes(2).map_err(|err| err.to_string())?;
    let ip6 = Ipv6Addr::from(ip_bytes);
    let ip = if let Some(ip4) = ip6.to_ipv4_mapped() {
        IpAddr::V4(ip4)
    } else {
        IpAddr::V6(ip6)
    };
    if ip.is_unspecified() {
        Ok(None)
    } else {
        Ok(Some(ip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    fn build_frame(magic: [u8; 4], command: &str, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + payload.len());
        out.extend_from_slice(&magic);
        let mut cmd = [0u8; 12];
        cmd[..command.len()].copy_from_slice(command.as_bytes());
        out.extend_from_slice(&cmd);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        let checksum = sha256d(payload);
        out.extend_from_slice(&checksum[..4]);
        out.extend_from_slice(payload);
        out
    }

    #[tokio::test]
    async fn read_message_is_cancel_safe_across_partial_frames() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let registry = Arc::new(PeerRegistry::default());
        let net_totals = Arc::new(NetTotals::default());
        let connect_fut = Peer::connect(addr, magic, PeerKind::Relay, registry, net_totals);
        let (peer_res, accept_res) = tokio::join!(connect_fut, listener.accept());
        let mut peer = peer_res.expect("peer connect");
        let (mut writer, _) = accept_res.expect("accept");

        let frame = build_frame(magic, "ping", &[1, 2, 3, 4, 5, 6, 7, 8]);
        // Send first 10 bytes (less than 24-byte header).
        writer.write_all(&frame[..10]).await.expect("write part 1");

        // Cancel read_message mid-frame via a short timeout.
        let timed = timeout(Duration::from_millis(30), peer.read_message()).await;
        assert!(timed.is_err(), "partial frame should time out cleanly");

        // Send remaining bytes; next read_message must recover the intact frame.
        writer.write_all(&frame[10..]).await.expect("write part 2");
        let (cmd, payload) = peer.read_message().await.expect("read complete frame");
        assert_eq!(cmd, "ping");
        assert_eq!(payload, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[tokio::test]
    async fn handshake_rejects_malformed_and_old_version_without_verack() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        // 1. Malformed version payload
        let registry = Arc::new(PeerRegistry::default());
        let net_totals = Arc::new(NetTotals::default());
        let (peer_res, accept_res) = tokio::join!(
            Peer::connect(addr, magic, PeerKind::Relay, registry, net_totals),
            listener.accept()
        );
        let mut peer = peer_res.expect("connect");
        let (mut remote, _) = accept_res.expect("accept");
        let bad_version = build_frame(magic, "version", &[0x01, 0x02]);
        remote
            .write_all(&bad_version)
            .await
            .expect("write bad version");
        let err = peer
            .handshake(0)
            .await
            .expect_err("must reject malformed version");
        assert!(err.contains("invalid version payload"), "got: {err}");

        // 2. Old protocol version below MIN_PEER_PROTO_VERSION
        let registry2 = Arc::new(PeerRegistry::default());
        let net_totals2 = Arc::new(NetTotals::default());
        let (peer_res2, accept_res2) = tokio::join!(
            Peer::connect(addr, magic, PeerKind::Relay, registry2, net_totals2),
            listener.accept()
        );
        let mut peer2 = peer_res2.expect("connect 2");
        let (mut remote2, _) = accept_res2.expect("accept 2");
        let mut old_ver_payload = build_version_payload(0, false, NODE_NETWORK);
        old_ver_payload[0..4].copy_from_slice(&100_000i32.to_le_bytes());
        let old_ver_frame = build_frame(magic, "version", &old_ver_payload);
        remote2
            .write_all(&old_ver_frame)
            .await
            .expect("write old version");
        let err2 = peer2
            .handshake(0)
            .await
            .expect_err("must reject old version");
        assert!(err2.contains("below minimum"), "got: {err2}");
    }

    #[test]
    fn snapshot_only_advertises_retained_history_after_a_full_window() {
        let peers =
            PeerRegistry::new_with_services(NODE_NETWORK | NODE_COMPACT_FILTERS | NODE_FLUX_V2);
        peers.restrict_snapshot_services(287);
        assert_eq!(peers.local_services(), NODE_FLUX_V2);
        peers.restrict_snapshot_services(288);
        assert_eq!(peers.local_services(), NODE_FLUX_V2 | NODE_NETWORK_LIMITED);
    }

    #[test]
    fn build_version_payload_advertises_local_services() {
        let full = build_version_payload(100, true, NODE_NETWORK);
        let full_info = parse_version(&full).expect("parse full version");
        assert_eq!(full_info.services, NODE_NETWORK);

        let lite = build_version_payload(100, true, NODE_NETWORK_LIMITED);
        let lite_info = parse_version(&lite).expect("parse lite version");
        assert_eq!(lite_info.services, NODE_NETWORK_LIMITED);
        assert_eq!(lite_info.services & NODE_NETWORK, 0);
        assert_eq!(lite_info.services & NODE_COMPACT_FILTERS, 0);

        let cf = build_version_payload(100, true, NODE_NETWORK | NODE_COMPACT_FILTERS);
        let cf_info = parse_version(&cf).expect("parse compact filter version");
        assert_eq!(cf_info.services, NODE_NETWORK | NODE_COMPACT_FILTERS);
        assert_ne!(cf_info.services & NODE_COMPACT_FILTERS, 0);
    }

    #[test]
    fn bip157_wire_messages_roundtrip_and_reject_invalid_payloads() {
        // 1. getcfilters
        let req_filters = GetCFilters {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            start_height: 42_000,
            stop_hash: [0x11; 32],
        };
        let raw = build_getcfilters_payload(&req_filters);
        assert_eq!(raw.len(), 37);
        assert_eq!(
            parse_getcfilters(&raw).expect("parse getcfilters"),
            req_filters
        );
        let mut bad = raw.clone();
        bad.push(0x00);
        assert!(parse_getcfilters(&bad).is_err());
        assert!(parse_getcfilters(&raw[..36]).is_err());

        // 2. cfilter
        let cfilter = CFilter {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            block_hash: [0x22; 32],
            filter: vec![0x03, 0xde, 0xad, 0xbe, 0xef],
        };
        let raw = build_cfilter_payload(&cfilter);
        assert_eq!(parse_cfilter(&raw).expect("parse cfilter"), cfilter);
        let mut bad = raw.clone();
        bad.push(0xff);
        assert!(parse_cfilter(&bad).is_err());
        assert!(parse_cfilter(&raw[..raw.len() - 1]).is_err());

        // 3. getcfheaders
        let req_headers = GetCFHeaders {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            start_height: 100,
            stop_hash: [0x33; 32],
        };
        let raw = build_getcfheaders_payload(&req_headers);
        assert_eq!(raw.len(), 37);
        assert_eq!(
            parse_getcfheaders(&raw).expect("parse getcfheaders"),
            req_headers
        );
        let mut bad = raw.clone();
        bad.push(0x01);
        assert!(parse_getcfheaders(&bad).is_err());

        // 4. cfheaders (including oversized > 2000 count rejection)
        let cfheaders = CFHeaders {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: [0x44; 32],
            prev_filter_header: [0x55; 32],
            filter_hashes: vec![[0x66; 32], [0x77; 32], [0x88; 32]],
        };
        let raw = build_cfheaders_payload(&cfheaders);
        assert_eq!(parse_cfheaders(&raw).expect("parse cfheaders"), cfheaders);
        let mut oversized_enc = Encoder::new();
        oversized_enc.write_u8(BIP157_FILTER_TYPE_BASIC);
        oversized_enc.write_hash_le(&[0x44; 32]);
        oversized_enc.write_hash_le(&[0x55; 32]);
        oversized_enc.write_varint(u64::from(BIP157_MAX_CFHEADERS_RANGE) + 1);
        assert!(parse_cfheaders(&oversized_enc.into_inner()).is_err());

        // 5. getcfcheckpt
        let req_checkpt = GetCFCheckpt {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: [0x99; 32],
        };
        let raw = build_getcfcheckpt_payload(&req_checkpt);
        assert_eq!(raw.len(), 33);
        assert_eq!(
            parse_getcfcheckpt(&raw).expect("parse getcfcheckpt"),
            req_checkpt
        );
        assert!(parse_getcfcheckpt(&raw[..32]).is_err());

        // 6. cfcheckpt
        let cfcheckpt = CFCheckpt {
            filter_type: BIP157_FILTER_TYPE_BASIC,
            stop_hash: [0xaa; 32],
            filter_headers: vec![[0xbb; 32], [0xcc; 32]],
        };
        let raw = build_cfcheckpt_payload(&cfcheckpt);
        assert_eq!(parse_cfcheckpt(&raw).expect("parse cfcheckpt"), cfcheckpt);
        let mut bad = raw.clone();
        bad.push(0x00);
        assert!(parse_cfcheckpt(&bad).is_err());
    }

    #[test]
    fn sendcmpct_and_cmpheaders_wire_roundtrip() {
        let raw = build_sendcmpct_payload(true, 1);
        assert_eq!(raw.len(), 9);
        assert_eq!(parse_sendcmpct(&raw).expect("parse sendcmpct"), (true, 1));

        let hdr = BlockHeader {
            version: fluxd_primitives::block::CURRENT_VERSION,
            prev_block: [0x11; 32],
            merkle_root: [0x22; 32],
            final_sapling_root: [0x33; 32],
            time: 1_700_000_000,
            bits: 0x1d00_ffff,
            nonce: [0x44; 32],
            solution: vec![0x99; 1344],
            nodes_collateral: fluxd_primitives::outpoint::OutPoint::null(),
            block_sig: Vec::new(),
        };
        let compact = vec![CompactBlockHeader::from_header(hdr)];
        let payload = build_cmpheaders_payload(&compact);
        let decoded = parse_cmpheaders(&payload).expect("parse cmpheaders");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].block_hash(), compact[0].block_hash());
    }

    #[tokio::test]
    async fn read_message_handles_pipelined_burst_frames_and_compacts_cursor() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let registry = Arc::new(PeerRegistry::default());
        let net_totals = Arc::new(NetTotals::default());
        let (peer_res, accept_res) = tokio::join!(
            Peer::connect(addr, magic, PeerKind::Block, registry, net_totals),
            listener.accept()
        );
        let mut peer = peer_res.expect("connect");
        let (mut writer, _) = accept_res.expect("accept");

        // Send 8 back-to-back 24 KiB frames in a single burst (> 192 KiB total,
        // crossing READ_BUF_COMPACT_THRESHOLD mid-burst).
        let mut burst = Vec::new();
        for idx in 0u8..8 {
            let body = vec![idx; 24 * 1024];
            burst.extend_from_slice(&build_frame(magic, "block", &body));
        }
        let writer_task = tokio::spawn(async move {
            writer.write_all(&burst).await.expect("write burst");
        });

        for idx in 0u8..8 {
            let (cmd, body) = peer.read_message().await.expect("read burst frame");
            assert_eq!(cmd, "block");
            assert_eq!(body.len(), 24 * 1024);
            assert!(body.iter().all(|&b| b == idx));
        }
        writer_task.await.expect("writer join");
        let (read_pos, read_len, _) = peer.transport.read_buf_stats();
        assert_eq!(read_pos, 0);
        assert_eq!(read_len, 0);
    }

    #[test]
    fn cmpctblock_getblocktxn_and_blocktxn_wire_roundtrip() {
        let req = BlockTransactionsRequest {
            block_hash: [0x55; 32],
            indexes: vec![1, 3, 9],
        };
        let req_bytes = build_getblocktxn_payload(&req);
        assert_eq!(parse_getblocktxn(&req_bytes).expect("parse req"), req);

        let tx = fluxd_primitives::transaction::Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![fluxd_primitives::transaction::TxIn {
                prevout: fluxd_primitives::outpoint::OutPoint::null(),
                script_sig: vec![0x01, 0x02],
                sequence: u32::MAX,
            }],
            vout: vec![fluxd_primitives::transaction::TxOut {
                value: 1000,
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
        let block = fluxd_primitives::block::Block {
            header: BlockHeader {
                version: fluxd_primitives::block::PON_VERSION,
                prev_block: [0x11; 32],
                merkle_root: [0x22; 32],
                final_sapling_root: [0x33; 32],
                time: 1_750_000_000,
                bits: 0x1e0ffff0,
                nonce: [0u8; 32],
                solution: Vec::new(),
                nodes_collateral: fluxd_primitives::outpoint::OutPoint {
                    hash: [0x44; 32],
                    index: 0,
                },
                block_sig: vec![0x30; 64],
            },
            transactions: vec![tx.clone()],
        };
        let cmpct = CompactBlock::from_block(&block, 42).expect("compact");
        let raw_cmpct = build_cmpctblock_payload(&cmpct).expect("encode cmpct");
        let decoded_cmpct = parse_cmpctblock(&raw_cmpct).expect("decode cmpct");
        assert_eq!(decoded_cmpct.header.hash(), block.header.hash());
        assert_eq!(decoded_cmpct.nonce, 42);

        let resp = BlockTransactions {
            block_hash: block.header.hash(),
            txn: vec![tx],
        };
        let raw_resp = build_blocktxn_payload(&resp).expect("encode blocktxn");
        let decoded_resp = parse_blocktxn(&raw_resp).expect("decode blocktxn");
        assert_eq!(decoded_resp.block_hash, resp.block_hash);
        assert_eq!(decoded_resp.txn.len(), 1);
    }

    #[test]
    fn addrv2_wire_roundtrip_and_mixed_network_ids() {
        let v4: SocketAddr = "203.0.113.5:16125".parse().expect("v4");
        let v6: SocketAddr = "[2001:db8::42]:16125".parse().expect("v6");
        let encoded = build_addrv2_payload(&[v4, v6], 1_750_000_000);
        let decoded = parse_addrv2(&encoded).expect("decode addrv2");
        assert_eq!(decoded, vec![v4, v6]);

        // Mixed payload containing IPv4 + TorV3 (32-byte overlay, skipped cleanly) + IPv6.
        let mut mixed = Encoder::new();
        mixed.write_varint(3);
        // Entry 1: IPv4
        mixed.write_u32_le(1_750_000_000);
        mixed.write_varint(NODE_NETWORK);
        mixed.write_u8(BIP155_NET_IPV4);
        mixed.write_varint(4);
        mixed.write_bytes(&[198, 51, 100, 9]);
        mixed.write_bytes(&16125u16.to_be_bytes());
        // Entry 2: TorV3 (32 bytes)
        mixed.write_u32_le(1_750_000_000);
        mixed.write_varint(NODE_NETWORK);
        mixed.write_u8(BIP155_NET_TORV3);
        mixed.write_varint(32);
        mixed.write_bytes(&[0xab; 32]);
        mixed.write_bytes(&16125u16.to_be_bytes());
        // Entry 3: IPv6
        mixed.write_u32_le(1_750_000_000);
        mixed.write_varint(NODE_NETWORK);
        mixed.write_u8(BIP155_NET_IPV6);
        mixed.write_varint(16);
        mixed.write_bytes(&Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 7).octets());
        mixed.write_bytes(&16125u16.to_be_bytes());
        let parsed = parse_addrv2(&mixed.into_inner()).expect("decode mixed addrv2");
        assert_eq!(
            parsed,
            vec![
                "198.51.100.9:16125".parse::<SocketAddr>().unwrap(),
                "[2001:db8::7]:16125".parse::<SocketAddr>().unwrap(),
            ]
        );

        // Wrong byte length for known network ID (IPv4 with 5 bytes) must error.
        let mut bad = Encoder::new();
        bad.write_varint(1);
        bad.write_u32_le(1_750_000_000);
        bad.write_varint(NODE_NETWORK);
        bad.write_u8(BIP155_NET_IPV4);
        bad.write_varint(5);
        bad.write_bytes(&[1, 2, 3, 4, 5]);
        bad.write_bytes(&16125u16.to_be_bytes());
        assert!(parse_addrv2(&bad.into_inner()).is_err());
    }

    #[test]
    fn parse_version_caps_user_agent_at_256_bytes() {
        let make_payload = |ua_len: usize, nonce: u64| {
            let mut enc = Encoder::new();
            enc.write_i32_le(PROTOCOL_VERSION);
            enc.write_u64_le(NODE_NETWORK);
            enc.write_i64_le(1_750_000_000);
            write_net_addr(&mut enc, NODE_NETWORK, [0u8; 16], 0);
            write_net_addr(&mut enc, NODE_NETWORK, [0u8; 16], 0);
            enc.write_u64_le(nonce);
            enc.write_var_str(&"a".repeat(ua_len));
            enc.write_i32_le(100);
            enc.write_u8(1);
            enc.into_inner()
        };

        let ok = parse_version(&make_payload(MAX_SUBVERSION_LENGTH, 42))
            .expect("256-byte user agent allowed");
        assert_eq!(ok.user_agent.len(), MAX_SUBVERSION_LENGTH);
        assert_eq!(ok.nonce, 42);

        let err = parse_version(&make_payload(MAX_SUBVERSION_LENGTH + 1, 42))
            .err()
            .expect("257-byte user agent must fail");
        assert!(err.contains("exceeds maximum"));
    }

    #[tokio::test]
    async fn handshake_rejects_self_connection_matching_local_nonce() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let registry = Arc::new(PeerRegistry::default());
        let net_totals = Arc::new(NetTotals::default());

        // Per-connection nonces are distinct and tracked in the bounded recent ring.
        let nonce_a = registry.generate_local_nonce();
        let nonce_b = registry.generate_local_nonce();
        assert_ne!(nonce_a, 0);
        assert_ne!(nonce_b, 0);
        assert_ne!(nonce_a, nonce_b);
        assert!(registry.is_local_nonce(nonce_a));
        assert!(registry.is_local_nonce(nonce_b));
        assert!(!registry.is_local_nonce(0));

        // 1. Remote echoing a previously generated local nonce on this registry is rejected.
        let connect_fut = Peer::connect(
            addr,
            magic,
            PeerKind::Relay,
            Arc::clone(&registry),
            Arc::clone(&net_totals),
        );
        let (peer_res, accept_res) = tokio::join!(connect_fut, listener.accept());
        let mut peer = peer_res.expect("peer connect");
        let (mut remote, _) = accept_res.expect("accept");

        let remote_task = tokio::spawn(async move {
            let version_payload = build_version_payload_with_nonce(10, true, NODE_NETWORK, nonce_a);
            let frame = build_frame(magic, "version", &version_payload);
            let _ = remote.write_all(&frame).await;
        });

        let err = peer
            .handshake(10)
            .await
            .expect_err("self-connection nonce must be rejected");
        assert!(err.contains("self-connection"));
        let _ = remote_task.await;

        // 2. Real self-connection (two Peer::handshake instances sharing one PeerRegistry)
        // generates fresh distinct nonces per side and still detects self-connection.
        let (out_res, in_res) = tokio::join!(
            Peer::connect(
                addr,
                magic,
                PeerKind::Relay,
                Arc::clone(&registry),
                Arc::clone(&net_totals),
            ),
            listener.accept()
        );
        let mut outbound = out_res.expect("outbound connect");
        let (in_stream, in_addr) = in_res.expect("inbound accept");
        let mut inbound = Peer::from_inbound(
            in_stream,
            in_addr,
            magic,
            PeerKind::Relay,
            Arc::clone(&registry),
            Arc::clone(&net_totals),
        );
        let (out_hs, in_hs) = tokio::join!(outbound.handshake(10), inbound.handshake(10));
        assert!(
            out_hs
                .as_ref()
                .is_err_and(|e| e.contains("self-connection"))
                || in_hs.as_ref().is_err_and(|e| e.contains("self-connection")),
            "expected self-connection detection: out={out_hs:?}, in={in_hs:?}"
        );

        // 3. Recent local nonces ring is capped at 256 entries.
        let fresh_registry = PeerRegistry::default();
        let first = fresh_registry.generate_local_nonce();
        let mut last = first;
        for _ in 0..MAX_RECENT_LOCAL_NONCES {
            last = fresh_registry.generate_local_nonce();
        }
        assert!(!fresh_registry.is_local_nonce(first));
        assert!(fresh_registry.is_local_nonce(last));
    }

    fn build_version_payload_with_addr_recv(ip: IpAddr, port: u16, nonce: u64) -> Vec<u8> {
        let mut enc = Encoder::new();
        enc.write_i32_le(PROTOCOL_VERSION);
        enc.write_u64_le(NODE_NETWORK);
        enc.write_i64_le(1_750_000_000);
        let ip_bytes = match ip {
            IpAddr::V4(v4) => {
                let mut out = [0u8; 16];
                out[10] = 0xff;
                out[11] = 0xff;
                out[12..16].copy_from_slice(&v4.octets());
                out
            }
            IpAddr::V6(v6) => v6.octets(),
        };
        write_net_addr(&mut enc, NODE_NETWORK, ip_bytes, port);
        write_net_addr(&mut enc, NODE_NETWORK, [0u8; 16], 0);
        enc.write_u64_le(nonce);
        enc.write_var_str(USER_AGENT);
        enc.write_i32_le(2_000_000);
        enc.write_u8(1);
        enc.into_inner()
    }

    #[test]
    fn user_agent_uses_pascal_case_fluxd_rust() {
        let expected = format!("/FluxdRust:{}/", env!("CARGO_PKG_VERSION"));
        assert_eq!(USER_AGENT, expected);
        let payload = build_version_payload(123, true, NODE_NETWORK);
        let info = parse_version(&payload).expect("parse version");
        assert_eq!(info.user_agent, expected);
    }

    #[test]
    fn parse_version_extracts_routable_addr_recv_ip_and_filters_private_loopback() {
        let public_v4: IpAddr = "45.33.32.156".parse().unwrap();
        let v4_info = parse_version(&build_version_payload_with_addr_recv(public_v4, 16125, 77))
            .expect("parse v4");
        assert_eq!(v4_info.addr_recv_ip, Some(public_v4));

        let public_v6: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        let v6_info = parse_version(&build_version_payload_with_addr_recv(public_v6, 16125, 78))
            .expect("parse v6");
        assert_eq!(v6_info.addr_recv_ip, Some(public_v6));

        let non_routable = [
            "0.0.0.0",
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.42",
            "169.254.10.20",
            "100.64.0.1",
            "192.0.2.1",
            "198.51.100.5",
            "203.0.113.9",
            "224.0.0.1",
            "240.0.0.1",
            "::",
            "::1",
            "fe80::1",
            "fc00::1",
            "fd87:d87e:eb43::1",
            "2001:db8::1",
            "ff02::1",
        ];
        for raw in non_routable {
            let ip: IpAddr = raw.parse().unwrap();
            let info = parse_version(&build_version_payload_with_addr_recv(ip, 16125, 79))
                .expect("parse non-routable");
            assert_eq!(
                info.addr_recv_ip, None,
                "non-routable IP {raw} should be filtered"
            );
        }
    }

    #[test]
    fn parse_onion_v3_endpoint_validates_base32_and_optional_port() {
        let valid_label = "abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrstuvwx";
        assert_eq!(valid_label.len(), 56);
        let valid_host = format!("{valid_label}.onion");

        assert_eq!(
            parse_onion_v3_endpoint(&valid_host, 16125),
            Some((valid_host.clone(), 16125))
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{valid_host}:26125"), 16125),
            Some((valid_host.clone(), 26125))
        );

        // Reject v2 (16 chars), wrong length, uppercase, invalid base32 digits (0,1,8,9),
        // clearnet hostnames, zero port, and malformed ports.
        assert_eq!(
            parse_onion_v3_endpoint("aaaaaaaaaaaaaaaa.onion", 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{}.onion", "a".repeat(55)), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{}.onion", "a".repeat(57)), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{}.onion", "A".repeat(56)), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{}0.onion", "a".repeat(55)), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{}1.onion", "a".repeat(55)), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{}8.onion", "a".repeat(55)), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{}9.onion", "a".repeat(55)), 16125),
            None
        );
        assert_eq!(parse_onion_v3_endpoint("example.com:16125", 16125), None);
        assert_eq!(parse_onion_v3_endpoint("127.0.0.1:16125", 16125), None);
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{valid_host}:0"), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{valid_host}:abc"), 16125),
            None
        );
        assert_eq!(
            parse_onion_v3_endpoint(&format!("{valid_host}:16125:extra"), 16125),
            None
        );
    }

    #[tokio::test]
    async fn handshake_exposes_observed_local_ip_and_send_self_addr_uses_negotiated_format() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        for send_addrv2 in [false, true] {
            let registry = Arc::new(PeerRegistry::default());
            let net_totals = Arc::new(NetTotals::default());
            let (peer_res, accept_res) = tokio::join!(
                Peer::connect(
                    addr,
                    magic,
                    PeerKind::Relay,
                    Arc::clone(&registry),
                    Arc::clone(&net_totals),
                ),
                listener.accept()
            );
            let mut peer = peer_res.expect("connect");
            let (in_stream, in_addr) = accept_res.expect("accept");
            let mut remote = Peer::from_inbound(
                in_stream,
                in_addr,
                magic,
                PeerKind::Relay,
                Arc::new(PeerRegistry::default()),
                Arc::new(NetTotals::default()),
            );

            let observed_ip: IpAddr = "45.33.32.156".parse().unwrap();
            let remote_task = tokio::spawn(async move {
                let (cmd, _) = remote.read_message().await.expect("read client version");
                assert_eq!(cmd, "version");
                let ver_payload = build_version_payload_with_addr_recv(observed_ip, 16125, 999);
                remote
                    .send_message("version", &ver_payload)
                    .await
                    .expect("send version");
                if send_addrv2 {
                    remote
                        .send_message("sendaddrv2", &[])
                        .await
                        .expect("send sendaddrv2");
                }
                remote.send_message("verack", &[]).await.expect("verack");

                // Drain handshake messages until we see addr or addrv2.
                loop {
                    let (cmd, payload) = remote.read_message().await.expect("read next");
                    if cmd == "addr" || cmd == "addrv2" {
                        return (cmd, payload);
                    }
                }
            });

            peer.handshake(100).await.expect("handshake");
            assert_eq!(peer.observed_local_ip(), Some(observed_ip));
            assert_eq!(peer.wants_addrv2(), send_addrv2);

            let advertised: IpAddr = "1.1.1.1".parse().unwrap();
            peer.send_self_addr(advertised, 16125, NODE_NETWORK)
                .await
                .expect("send_self_addr");

            let (cmd, payload) = remote_task.await.expect("join remote");
            if send_addrv2 {
                assert_eq!(cmd, "addrv2");
                assert_eq!(
                    parse_addrv2(&payload).expect("parse addrv2"),
                    vec![SocketAddr::new(advertised, 16125)]
                );
            } else {
                assert_eq!(cmd, "addr");
                assert_eq!(
                    parse_addr(&payload).expect("parse addr"),
                    vec![SocketAddr::new(advertised, 16125)]
                );
            }
        }
    }

    #[tokio::test]
    async fn connect_onion_routes_via_socks5_and_hides_observed_local_ip() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy_addr = listener.local_addr().expect("proxy addr");
        let onion = format!("{}.onion", "b".repeat(56));
        let expected_onion = onion.clone();

        let proxy_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut greeting = [0u8; 4];
            sock.read_exact(&mut greeting).await.expect("greeting");
            assert_eq!(greeting, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x00]).await.expect("greeting reply");

            let mut hdr = [0u8; 4];
            sock.read_exact(&mut hdr).await.expect("connect hdr");
            assert_eq!(hdr, [0x05, 0x01, 0x00, 0x03]);
            let mut len = [0u8; 1];
            sock.read_exact(&mut len).await.expect("len");
            let mut host = vec![0u8; usize::from(len[0])];
            sock.read_exact(&mut host).await.expect("host");
            let mut port = [0u8; 2];
            sock.read_exact(&mut port).await.expect("port");
            assert_eq!(String::from_utf8(host).unwrap(), expected_onion);
            assert_eq!(u16::from_be_bytes(port), 16125);
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x23, 0x5a])
                .await
                .expect("connect ok");

            // Act as remote P2P peer over the proxied stream.
            let mut remote = Peer::from_inbound(
                sock,
                proxy_addr,
                magic,
                PeerKind::Relay,
                Arc::new(PeerRegistry::default()),
                Arc::new(NetTotals::default()),
            );
            let (cmd, _) = remote.read_message().await.expect("version");
            assert_eq!(cmd, "version");
            let ver =
                build_version_payload_with_addr_recv("45.33.32.156".parse().unwrap(), 16125, 12345);
            remote
                .send_message("version", &ver)
                .await
                .expect("send ver");
            remote.send_message("verack", &[]).await.expect("verack");
            // Keep socket open until the client completes its verack reply.
            loop {
                let (cmd, _) = remote.read_message().await.expect("read client reply");
                if cmd == "verack" {
                    break;
                }
            }
        });

        let registry = Arc::new(PeerRegistry::default());
        let net_totals = Arc::new(NetTotals::default());
        let mut peer = Peer::connect_onion(
            &onion,
            16125,
            proxy_addr,
            magic,
            PeerKind::Relay,
            Arc::clone(&registry),
            Arc::clone(&net_totals),
        )
        .await
        .expect("connect_onion");

        assert_eq!(peer.remote_host(), Some(format!("{onion}:16125").as_str()));
        assert_eq!(peer.display_addr(), format!("{onion}:16125"));
        let snap = registry.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].display_addr(), format!("{onion}:16125"));

        peer.handshake(10).await.expect("onion handshake");
        // Never treat a peer-reported IP over a SOCKS5/Tor proxy as our local external IP.
        assert_eq!(peer.observed_local_ip(), None);

        proxy_task.await.expect("proxy task");
    }

    #[tokio::test]
    async fn connect_with_proxy_routes_ipv4_via_socks5_and_hides_observed_local_ip() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy_addr = listener.local_addr().expect("proxy addr");
        let target: SocketAddr = "45.33.32.156:16125".parse().unwrap();

        let proxy_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut greeting = [0u8; 4];
            sock.read_exact(&mut greeting).await.expect("greeting");
            assert_eq!(greeting, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x00]).await.expect("greeting reply");

            let mut req = [0u8; 10];
            sock.read_exact(&mut req).await.expect("connect req");
            assert_eq!(req[0..4], [0x05, 0x01, 0x00, 0x01]);
            assert_eq!(req[4..8], [45, 33, 32, 156]);
            assert_eq!(u16::from_be_bytes([req[8], req[9]]), 16125);
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x23, 0x5a])
                .await
                .expect("connect ok");

            let mut remote = Peer::from_inbound(
                sock,
                proxy_addr,
                magic,
                PeerKind::Relay,
                Arc::new(PeerRegistry::default()),
                Arc::new(NetTotals::default()),
            );
            let (cmd, _) = remote.read_message().await.expect("version");
            assert_eq!(cmd, "version");
            let ver =
                build_version_payload_with_addr_recv("1.1.1.1".parse().unwrap(), 16125, 54321);
            remote
                .send_message("version", &ver)
                .await
                .expect("send ver");
            remote.send_message("verack", &[]).await.expect("verack");
            loop {
                let (cmd, _) = remote.read_message().await.expect("read client reply");
                if cmd == "verack" {
                    break;
                }
            }
        });

        let registry = Arc::new(PeerRegistry::default());
        let net_totals = Arc::new(NetTotals::default());
        let mut peer = Peer::connect_with_proxy(
            target,
            Some(proxy_addr),
            magic,
            PeerKind::Relay,
            Arc::clone(&registry),
            Arc::clone(&net_totals),
        )
        .await
        .expect("connect_with_proxy");

        assert_eq!(peer.addr(), target);
        assert_eq!(peer.remote_host(), None);
        peer.handshake(10).await.expect("proxied handshake");
        assert_eq!(peer.observed_local_ip(), None);

        proxy_task.await.expect("proxy task");
    }

    #[test]
    fn parse_version_sanitizes_terminal_controls_and_bidi_overrides() {
        let mut encoder = Encoder::new();
        encoder.write_i32_le(PROTOCOL_VERSION);
        encoder.write_u64_le(NODE_NETWORK);
        encoder.write_i64_le(1_700_000_000);
        write_net_addr(&mut encoder, NODE_NETWORK, [0u8; 16], 0);
        write_net_addr(&mut encoder, NODE_NETWORK, [0u8; 16], 0);
        encoder.write_u64_le(42);
        let hostile_ua = "/MagicBean:\x1b[31m9.1.0\u{202E}evil\u{009B}2J\r\n/";
        encoder.write_varint(hostile_ua.len() as u64);
        encoder.write_bytes(hostile_ua.as_bytes());
        encoder.write_i32_le(3_200_000);
        encoder.write_u8(1);

        let info = parse_version(&encoder.into_inner()).expect("parse hostile version");
        assert!(!info.user_agent.contains('\x1b'));
        assert!(!info.user_agent.contains('\u{202E}'));
        assert!(!info.user_agent.contains('\u{009B}'));
        assert!(!info.user_agent.contains('\r'));
        assert!(!info.user_agent.contains('\n'));
        assert!(info.user_agent.starts_with("/MagicBean:"));
    }

    #[tokio::test]
    async fn read_message_rejects_oversized_block_and_handshake_and_avoids_eager_alloc() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        // 1. Oversized block header (> MAX_BLOCK_PAYLOAD_SIZE) is rejected immediately on the
        //    24-byte header alone without reading or allocating megabytes.
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut header = [0u8; 24];
            header[0..4].copy_from_slice(&magic);
            header[4..9].copy_from_slice(b"block");
            header[16..20].copy_from_slice(&((MAX_BLOCK_PAYLOAD_SIZE as u32) + 1).to_le_bytes());
            sock.write_all(&header).await.expect("write header");
        });
        let stream = TcpStream::connect(addr).await.expect("connect");
        let mut peer = Peer::from_inbound(
            stream,
            addr,
            magic,
            PeerKind::Block,
            Arc::new(PeerRegistry::default()),
            Arc::new(NetTotals::default()),
        );
        let err = peer
            .read_message()
            .await
            .expect_err("oversized block must fail");
        assert!(err.contains("payload too large"));
        let (_, _, cap) = peer.transport.read_buf_stats();
        assert!(cap <= READ_BUF_SHRINK_THRESHOLD);
        server.await.expect("server");

        // 2. Partial 2 MiB frame header only reserves a bounded chunk rather than eagerly
        //    allocating the entire declared frame length on EOF.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut header = [0u8; 24];
            header[0..4].copy_from_slice(&magic);
            header[4..9].copy_from_slice(b"block");
            header[16..20].copy_from_slice(&(1_900_000u32).to_le_bytes());
            sock.write_all(&header).await.expect("write header");
            drop(sock);
        });
        let stream = TcpStream::connect(addr).await.expect("connect");
        let mut peer = Peer::from_inbound(
            stream,
            addr,
            magic,
            PeerKind::Block,
            Arc::new(PeerRegistry::default()),
            Arc::new(NetTotals::default()),
        );
        let err = peer
            .read_message()
            .await
            .expect_err("truncated frame must fail with eof");
        assert!(err.contains("eof"));
        let (_, _, cap) = peer.transport.read_buf_stats();
        assert!(
            cap <= 256 * 1024,
            "read_buf eagerly allocated {cap} bytes for a 24-byte header",
        );
        server.await.expect("server");
    }

    #[test]
    fn bip155_tor_v3_addrv2_roundtrip_and_clearnet_separation() {
        let pk1 = [0x42u8; 32];
        let pk2 = [0x9au8; 32];
        let payload =
            build_tor_v3_addrv2_payload(&[(pk1, 16125), (pk2, 26125)], NODE_NETWORK, 1_700_000_123);

        // Legacy clearnet-only view ignores Tor v3 entries.
        assert!(parse_addrv2(&payload).expect("clearnet view").is_empty());

        // Full BIP 155 parser extracts validated Tor v3 entries cleanly.
        let parsed = parse_addrv2_full(&payload).expect("full parse");
        assert!(parsed.clearnet.is_empty());
        assert_eq!(parsed.tor_v3.len(), 2);
        assert_eq!(parsed.tor_v3[0].pubkey, pk1);
        assert_eq!(parsed.tor_v3[0].port, 16125);
        assert_eq!(parsed.tor_v3[0].services, NODE_NETWORK);
        assert_eq!(parsed.tor_v3[0].time, 1_700_000_123);
        assert_eq!(parsed.tor_v3[1].pubkey, pk2);
        assert_eq!(parsed.tor_v3[1].port, 26125);

        // Derived `.onion` hostname roundtrips back to the exact same 32-byte pubkey.
        let onion = crate::tor_control::tor_v3_pubkey_to_onion(&parsed.tor_v3[0].pubkey);
        assert_eq!(
            crate::tor_control::onion_v3_host_to_pubkey(&onion).expect("valid onion"),
            pk1
        );

        // Wrong Tor v3 payload length (31 bytes instead of 32) must fail BIP 155 validation.
        let mut bad = Encoder::new();
        bad.write_varint(1);
        bad.write_u32_le(1_700_000_123);
        bad.write_varint(NODE_NETWORK);
        bad.write_u8(BIP155_NET_TORV3);
        bad.write_varint(31);
        bad.write_bytes(&[0x11u8; 31]);
        bad.write_bytes(&16125u16.to_be_bytes());
        assert!(parse_addrv2_full(&bad.into_inner()).is_err());
    }

    #[tokio::test]
    async fn send_self_onion_addr_requires_addrv2_and_sends_bip155_tor_v3() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let pubkey = [0x55u8; 32];

        for negotiate_addrv2 in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let registry = Arc::new(PeerRegistry::default());
            let net_totals = Arc::new(NetTotals::default());

            let server = tokio::spawn(async move {
                let (sock, peer_addr) = listener.accept().await.expect("accept");
                let mut remote = Peer::from_inbound(
                    sock,
                    peer_addr,
                    magic,
                    PeerKind::Relay,
                    Arc::new(PeerRegistry::default()),
                    Arc::new(NetTotals::default()),
                );
                let (cmd, _) = remote.read_message().await.expect("client version");
                assert_eq!(cmd, "version");
                let ver = build_version_payload(100, true, NODE_NETWORK);
                remote.send_message("version", &ver).await.expect("ver");
                if negotiate_addrv2 {
                    remote
                        .send_message("sendaddrv2", &[])
                        .await
                        .expect("sendaddrv2");
                }
                remote.send_message("verack", &[]).await.expect("verack");
                loop {
                    let (cmd, _) = remote.read_message().await.expect("handshake read");
                    if cmd == "verack" {
                        break;
                    }
                }
                if negotiate_addrv2 {
                    loop {
                        let (cmd, payload) = remote.read_message().await.expect("post handshake");
                        if cmd == "addrv2" {
                            return Some(payload);
                        }
                    }
                }
                None
            });

            let mut client = Peer::connect(addr, magic, PeerKind::Relay, registry, net_totals)
                .await
                .expect("connect");
            client.handshake(100).await.expect("handshake");
            assert_eq!(client.wants_addrv2(), negotiate_addrv2);

            let send_res = client
                .send_self_onion_addr(&pubkey, 16125, NODE_NETWORK)
                .await;
            if negotiate_addrv2 {
                send_res.expect("addrv2 peer accepts self onion");
                let payload = server.await.expect("join").expect("received addrv2");
                let parsed = parse_addrv2_full(&payload).expect("parse addrv2");
                assert!(parsed.clearnet.is_empty());
                assert_eq!(parsed.tor_v3.len(), 1);
                assert_eq!(parsed.tor_v3[0].pubkey, pubkey);
                assert_eq!(parsed.tor_v3[0].port, 16125);
            } else {
                assert!(
                    send_res.is_err(),
                    "legacy non-addrv2 peer must never receive .onion self-advertisement"
                );
                drop(client);
                let _ = server.await;
            }
        }
    }

    #[tokio::test]
    async fn v2_peer_handshake_p2p_messages_and_registry_summary() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server_registry =
            Arc::new(PeerRegistry::new_with_services(NODE_NETWORK | NODE_FLUX_V2));
        let server_totals = Arc::new(NetTotals::default());
        let server_reg_clone = Arc::clone(&server_registry);
        let server_totals_clone = Arc::clone(&server_totals);

        let server_task = tokio::spawn(async move {
            let (sock, remote_addr) = listener.accept().await.expect("accept");
            let mut peer = Peer::accept_inbound(
                sock,
                remote_addr,
                magic,
                PeerKind::Relay,
                server_reg_clone,
                server_totals_clone,
                true,
                false,
                Duration::from_secs(5),
            )
            .await
            .expect("accept v2 inbound");
            assert_eq!(peer.transport_protocol(), TransportVersion::V2);
            peer.handshake(250_000).await.expect("server handshake");
            assert_ne!(peer.remote_services() & NODE_FLUX_V2, 0);

            // Receive ping, headers, tx over encrypted v2 and respond.
            loop {
                let (cmd, payload) = peer.read_message().await.expect("server read");
                match cmd.as_str() {
                    "ping" => peer.send_message("pong", &payload).await.expect("pong"),
                    "headers" => {
                        assert_eq!(payload, b"hdr-bytes");
                        peer.send_decoy(b"server-decoy").await.expect("decoy");
                        peer.send_message("tx", b"tx-bytes").await.expect("tx");
                        break;
                    }
                    _ => {}
                }
            }
            peer
        });

        let client_registry =
            Arc::new(PeerRegistry::new_with_services(NODE_NETWORK | NODE_FLUX_V2));
        let client_totals = Arc::new(NetTotals::default());
        let mut client = Peer::connect_with_transport(
            addr,
            None,
            magic,
            PeerKind::Relay,
            Arc::clone(&client_registry),
            Arc::clone(&client_totals),
            TransportPreference::V2WithV1Fallback,
        )
        .await
        .expect("connect v2");
        assert_eq!(client.transport_protocol(), TransportVersion::V2);
        client.handshake(250_000).await.expect("client handshake");

        client.send_ping(0x1122_3344_5566_7788).await.expect("ping");
        loop {
            let (cmd, payload) = client.read_message().await.expect("read pong");
            if cmd == "pong" {
                assert_eq!(parse_pong_nonce(&payload), Some(0x1122_3344_5566_7788));
                break;
            }
        }
        client
            .send_message("headers", b"hdr-bytes")
            .await
            .expect("headers");
        loop {
            let (cmd, payload) = client.read_message().await.expect("read tx");
            if cmd == "tx" {
                assert_eq!(payload, b"tx-bytes");
                break;
            }
        }

        let server_peer = server_task.await.expect("join server");
        assert_eq!(client.v2_session_id(), server_peer.v2_session_id());
        assert_eq!(
            client.v2_session_id_prefix(),
            server_peer.v2_session_id_prefix()
        );
        assert_eq!(
            client_registry.transport_summary(),
            PeerTransportSummary {
                total: 1,
                v1: 0,
                v2: 1,
            }
        );
        assert_eq!(
            server_registry.transport_summary(),
            PeerTransportSummary {
                total: 1,
                v1: 0,
                v2: 1,
            }
        );
        let snap = client_registry.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].transport_protocol, TransportVersion::V2);
        assert_eq!(snap[0].v2_session_id, client.v2_session_id_prefix());
    }

    #[tokio::test]
    async fn v2_initiator_automatically_falls_back_to_v1_on_legacy_server_without_penalty() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        // Legacy v1-only mock server:
        // Connection 1 (v2 probe): reads first 4 bytes != magic and closes cleanly (simulating
        // C++ fluxd rejecting invalid message start).
        // Connection 2 (v1 fallback reconnect): completes normal v1 version/verack handshake.
        // Connection 3 (cached v1-only reconnect): immediately arrives as v1 without probing v2!
        let server_task = tokio::spawn(async move {
            // Conn 1: v2 probe -> reject non-magic by closing socket.
            let (mut sock1, _) = listener.accept().await.expect("accept 1");
            let mut prefix = [0u8; 4];
            sock1.read_exact(&mut prefix).await.expect("read probe");
            assert_ne!(prefix, magic, "first attempt should be a v2 probe");
            drop(sock1);

            // Conn 2: immediate v1 fallback reconnect -> must start with network magic!
            for nonce in [1001u64, 1002u64] {
                let (mut sock, remote_addr) = listener.accept().await.expect("accept v1");
                let mut prefix = [0u8; 4];
                sock.read_exact(&mut prefix).await.expect("read v1 magic");
                assert_eq!(
                    prefix, magic,
                    "fallback/cached connect must be v1 cleartext"
                );
                let transport = P2pTransport::from_v1_buffered(sock, &prefix);
                let mut remote = Peer::from_inbound_transport(
                    transport,
                    remote_addr,
                    magic,
                    PeerKind::Relay,
                    Arc::new(PeerRegistry::default()),
                    Arc::new(NetTotals::default()),
                );
                let (cmd, _) = remote.read_message().await.expect("read version");
                assert_eq!(cmd, "version");
                let ver = build_version_payload_with_nonce(300_000, true, NODE_NETWORK, nonce);
                remote
                    .send_message("version", &ver)
                    .await
                    .expect("send version");
                remote.send_message("verack", &[]).await.expect("verack");
                loop {
                    let (cmd, _) = remote.read_message().await.expect("drain");
                    if cmd == "verack" {
                        break;
                    }
                }
            }
        });

        let registry = Arc::new(PeerRegistry::new_with_services(NODE_NETWORK | NODE_FLUX_V2));
        let net_totals = Arc::new(NetTotals::default());
        registry.note_peer_v2_capable(addr);
        assert_eq!(
            registry.outbound_transport_preference(addr),
            TransportPreference::V2WithV1Fallback
        );

        let mut peer1 = Peer::connect_with_transport(
            addr,
            None,
            magic,
            PeerKind::Relay,
            Arc::clone(&registry),
            Arc::clone(&net_totals),
            TransportPreference::V2WithV1Fallback,
        )
        .await
        .expect("must gracefully fall back to v1");
        assert_eq!(peer1.transport_protocol(), TransportVersion::V1);
        assert_eq!(peer1.v2_session_id(), None);
        assert!(registry.is_peer_v1_only(addr));
        assert_eq!(
            registry.outbound_transport_preference(addr),
            TransportPreference::V1Only
        );
        peer1
            .handshake(300_000)
            .await
            .expect("v1 fallback handshake");
        drop(peer1);

        // Subsequent connection skips v2 probe entirely because peer is cached as v1-only.
        let mut peer2 = Peer::connect_with_transport(
            addr,
            None,
            magic,
            PeerKind::Relay,
            Arc::clone(&registry),
            Arc::clone(&net_totals),
            TransportPreference::V2WithV1Fallback,
        )
        .await
        .expect("cached v1 connect");
        assert_eq!(peer2.transport_protocol(), TransportVersion::V1);
        peer2.handshake(300_000).await.expect("second v1 handshake");
        drop(peer2);

        server_task.await.expect("server join");
    }

    #[tokio::test]
    async fn v2_works_over_socks5_proxied_stream() {
        let magic = [0x24, 0xe9, 0x27, 0x64];
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy_addr = listener.local_addr().expect("proxy addr");
        let target: SocketAddr = "45.33.32.156:16125".parse().unwrap();

        let proxy_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut greeting = [0u8; 4];
            sock.read_exact(&mut greeting).await.expect("greeting");
            assert_eq!(greeting, [0x05, 0x02, 0x00, 0x02]);
            sock.write_all(&[0x05, 0x00]).await.expect("greeting reply");
            let mut req = [0u8; 10];
            sock.read_exact(&mut req).await.expect("connect req");
            sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x23, 0x5a])
                .await
                .expect("connect ok");

            let mut remote = Peer::accept_inbound(
                sock,
                proxy_addr,
                magic,
                PeerKind::Relay,
                Arc::new(PeerRegistry::new_with_services(NODE_NETWORK | NODE_FLUX_V2)),
                Arc::new(NetTotals::default()),
                true,
                false,
                Duration::from_secs(5),
            )
            .await
            .expect("v2 accept over socks5");
            assert_eq!(remote.transport_protocol(), TransportVersion::V2);
            remote.handshake(100).await.expect("remote handshake");
            remote.v2_session_id()
        });

        let registry = Arc::new(PeerRegistry::new_with_services(NODE_NETWORK | NODE_FLUX_V2));
        let net_totals = Arc::new(NetTotals::default());
        let mut peer = Peer::connect_with_transport(
            target,
            Some(proxy_addr),
            magic,
            PeerKind::Relay,
            Arc::clone(&registry),
            Arc::clone(&net_totals),
            TransportPreference::V2Only,
        )
        .await
        .expect("v2 connect over socks5");
        assert_eq!(peer.transport_protocol(), TransportVersion::V2);
        peer.handshake(100).await.expect("client handshake");
        let remote_sid = proxy_task.await.expect("proxy task");
        assert_eq!(peer.v2_session_id(), remote_sid);
    }

    #[test]
    fn v2_hint_cache_evicts_oldest_and_expired_entries_at_capacity() {
        let registry = PeerRegistry::new_with_services(NODE_NETWORK | NODE_FLUX_V2);
        let addr_for = |idx: u32| -> SocketAddr {
            let b1 = ((idx >> 16) & 0xff) as u8;
            let b2 = ((idx >> 8) & 0xff) as u8;
            let b3 = (idx & 0xff) as u8;
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, b1, b2, b3)), 16125)
        };

        // 1. Fill the cache to MAX_V2_HINT_CACHE (4,096) entries.
        let t0 = StdInstant::now();
        for idx in 0..(MAX_V2_HINT_CACHE as u32) {
            registry.note_peer_v2_capable_at(addr_for(idx), t0);
        }
        assert_eq!(
            registry.v2_hint_peers.lock().unwrap().entries.len(),
            MAX_V2_HINT_CACHE
        );

        // Refresh entry 0 so entry 1 becomes the oldest entry to be evicted first.
        let t1 = t0 + Duration::from_secs(10);
        registry.note_peer_v2_capable_at(addr_for(0), t1);

        // 2. Insert 32 additional fresh peers past capacity; oldest entries must be evicted and
        // fresh peers must be cached while total cache size remains bounded at MAX_V2_HINT_CACHE.
        let extra = 32u32;
        for offset in 0..extra {
            let fresh = addr_for(MAX_V2_HINT_CACHE as u32 + offset);
            registry.note_peer_v2_capable_at(fresh, t1);
            assert!(registry.has_v2_hint_at(fresh, t1));
            assert_eq!(
                registry.outbound_transport_preference(fresh),
                TransportPreference::V2WithV1Fallback
            );
        }
        assert_eq!(
            registry.v2_hint_peers.lock().unwrap().entries.len(),
            MAX_V2_HINT_CACHE
        );
        // Refreshed entry 0 survived; oldest unrefreshed entries 1..=extra were evicted.
        assert!(registry.has_v2_hint_at(addr_for(0), t1));
        for evicted_idx in 1..=extra {
            assert!(!registry.has_v2_hint_at(addr_for(evicted_idx), t1));
            assert_eq!(
                registry.outbound_transport_preference(addr_for(evicted_idx)),
                TransportPreference::V1Only
            );
        }
        // Entry right after the evicted slice is still present.
        assert!(registry.has_v2_hint_at(addr_for(extra + 1), t1));

        // 3. TTL expiration: after V2_HINT_TTL_SECS, stale entries at t0 expire while fresher
        // entries at t1 remain valid and are not evicted when inserting new peers.
        let t_expired_t0 = t0 + Duration::from_secs(V2_HINT_TTL_SECS + 1);
        assert!(
            !registry.has_v2_hint_at(addr_for(extra + 1), t_expired_t0),
            "entry older than V2_HINT_TTL_SECS must expire"
        );
        assert!(
            registry.has_v2_hint_at(addr_for(0), t_expired_t0),
            "recently refreshed entry must remain valid before its own TTL"
        );

        let brand_new = addr_for(MAX_V2_HINT_CACHE as u32 + 10_000);
        registry.note_peer_v2_capable_at(brand_new, t_expired_t0);
        assert!(registry.has_v2_hint_at(brand_new, t_expired_t0));
        assert!(registry.has_v2_hint_at(addr_for(0), t_expired_t0));
        // Once past t1 + TTL, even refreshed entries expire cleanly.
        let t_all_expired = t1 + Duration::from_secs(V2_HINT_TTL_SECS + 1);
        assert!(!registry.has_v2_hint_at(addr_for(0), t_all_expired));
    }
}
