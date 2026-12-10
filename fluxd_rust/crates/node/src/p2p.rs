use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_consensus::constants::{PROTOCOL_VERSION, SENDHEADERS_VERSION};
use fluxd_primitives::block::{BlockHeader, CompactBlockHeader};
use fluxd_primitives::compact_block::{BlockTransactions, BlockTransactionsRequest, CompactBlock};
use fluxd_primitives::encoding::{Decoder, Encoder};
use fluxd_primitives::hash::sha256d;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{timeout, timeout_at, Duration, Instant};

const MAX_PAYLOAD_SIZE: usize = 4 * 1024 * 1024;
const MAX_HEADERS_RESULTS: usize = 160;
pub const MAX_CMPHEADERS_RESULTS: usize = 2000;
const MAX_ADDR_RESULTS: usize = 1000;
const MAX_INV_RESULTS: usize = 50_000;
const MIN_PEER_PROTO_VERSION: i32 = 170_002;
const READ_BUF_SHRINK_THRESHOLD: usize = 256 * 1024;
const READ_BUF_COMPACT_THRESHOLD: usize = 64 * 1024;
const READ_BUF_CHUNK_RESERVE: usize = 64 * 1024;
pub const NODE_NETWORK: u64 = 1;
pub const NODE_NETWORK_LIMITED: u64 = 1 << 10;
pub const MSG_TX: u32 = 1;
pub const MSG_BLOCK: u32 = 2;
/// Flux v9.1.0 BIP 152 compact block inv type (11; type 4 is MSG_SPORK on Flux).
pub const MSG_CMPCT_BLOCK: u32 = 11;
const SEND_TIMEOUT_SECS: u64 = 10;
const HANDSHAKE_READ_TIMEOUT_SECS: u64 = 30;
const MAX_SUBVERSION_LENGTH: usize = 256;
const MAX_RECENT_LOCAL_NONCES: usize = 256;
const USER_AGENT: &str = concat!("/fluxd-rust:", env!("CARGO_PKG_VERSION"), "/");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerKind {
    Block,
    Header,
    Relay,
}

#[derive(Clone, Debug)]
pub struct PeerInfoSnapshot {
    pub addr: SocketAddr,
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
}

#[derive(Clone, Debug)]
struct PeerEntry {
    addr: SocketAddr,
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
}

#[derive(Debug)]
pub struct PeerRegistry {
    next_id: AtomicU64,
    local_services: u64,
    recent_local_nonces: Mutex<VecDeque<u64>>,
    peers: Mutex<HashMap<u64, PeerEntry>>,
    disconnect_requests: Mutex<HashSet<SocketAddr>>,
}

impl Default for PeerRegistry {
    fn default() -> Self {
        Self::new_with_services(NODE_NETWORK)
    }
}

impl PeerRegistry {
    pub fn new_with_services(local_services: u64) -> Self {
        Self {
            next_id: AtomicU64::new(0),
            local_services,
            recent_local_nonces: Mutex::new(VecDeque::with_capacity(MAX_RECENT_LOCAL_NONCES)),
            peers: Mutex::new(HashMap::new()),
            disconnect_requests: Mutex::new(HashSet::new()),
        }
    }

    pub fn local_services(&self) -> u64 {
        self.local_services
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
    fn register_internal(&self, addr: SocketAddr, kind: PeerKind, inbound: bool) -> u64 {
        let now = SystemTime::now();
        let entry = PeerEntry {
            addr,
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

    pub fn register(&self, addr: SocketAddr, kind: PeerKind) -> u64 {
        self.register_internal(addr, kind, false)
    }

    pub fn register_inbound(&self, addr: SocketAddr, kind: PeerKind) -> u64 {
        self.register_internal(addr, kind, true)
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
        self.connections
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_sub(1))
            })
            .ok();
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
    stream: TcpStream,
    read_buf: Vec<u8>,
    read_pos: usize,
    magic: [u8; 4],
    remote_height: i32,
    remote_version: i32,
    remote_services: u64,
    remote_user_agent: String,
    handshake_rtt_ms: u32,
    peer_wants_addrv2: bool,
    kind: PeerKind,
    addr: SocketAddr,
    registry_id: u64,
    registry: Arc<PeerRegistry>,
    net_totals: Arc<NetTotals>,
}

impl Peer {
    pub async fn connect(
        addr: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Result<Self, String> {
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|err| err.to_string())?;
        let _ = stream.set_nodelay(true);
        net_totals.inc_connections();
        let registry_id = registry.register(addr, kind);
        Ok(Self {
            stream,
            read_buf: Vec::new(),
            read_pos: 0,
            magic,
            remote_height: -1,
            remote_version: 0,
            remote_services: 0,
            remote_user_agent: String::new(),
            handshake_rtt_ms: 0,
            peer_wants_addrv2: false,
            kind,
            addr,
            registry_id,
            registry,
            net_totals,
        })
    }

    pub fn from_inbound(
        stream: TcpStream,
        addr: SocketAddr,
        magic: [u8; 4],
        kind: PeerKind,
        registry: Arc<PeerRegistry>,
        net_totals: Arc<NetTotals>,
    ) -> Self {
        let _ = stream.set_nodelay(true);
        net_totals.inc_connections();
        let registry_id = registry.register_inbound(addr, kind);
        Self {
            stream,
            read_buf: Vec::new(),
            read_pos: 0,
            magic,
            remote_height: -1,
            remote_version: 0,
            remote_services: 0,
            remote_user_agent: String::new(),
            handshake_rtt_ms: 0,
            peer_wants_addrv2: false,
            kind,
            addr,
            registry_id,
            registry,
            net_totals,
        }
    }

    pub async fn send_message(&mut self, command: &str, payload: &[u8]) -> Result<(), String> {
        let mut header = Vec::with_capacity(24 + payload.len());
        header.extend_from_slice(&self.magic);
        let mut command_bytes = [0u8; 12];
        let cmd = command.as_bytes();
        if cmd.len() > 12 {
            return Err("command too long".to_string());
        }
        command_bytes[..cmd.len()].copy_from_slice(cmd);
        header.extend_from_slice(&command_bytes);
        header.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        let checksum = sha256d(payload);
        header.extend_from_slice(&checksum[..4]);
        header.extend_from_slice(payload);
        timeout(
            Duration::from_secs(SEND_TIMEOUT_SECS),
            self.stream.write_all(&header),
        )
        .await
        .map_err(|_| "peer write timed out".to_string())?
        .map_err(|err| err.to_string())?;
        self.net_totals.add_sent(header.len());
        self.registry.note_send(self.registry_id, header.len());
        Ok(())
    }

    /// Cancel-safe P2P frame reader backed by `self.read_buf` + `self.read_pos`.
    /// Dropping the returned future mid-frame (e.g. inside `tokio::select!` or `timeout`)
    /// preserves any partial bytes already read from the TCP stream without `O(N)` front-drains.
    pub async fn read_message(&mut self) -> Result<(String, Vec<u8>), String> {
        loop {
            let unread = self.read_buf.len() - self.read_pos;
            if unread >= 24 {
                let start = self.read_pos;
                if self.read_buf[start..start + 4] != self.magic {
                    return Err("invalid magic".to_string());
                }
                let length = u32::from_le_bytes([
                    self.read_buf[start + 16],
                    self.read_buf[start + 17],
                    self.read_buf[start + 18],
                    self.read_buf[start + 19],
                ]) as usize;
                if length > MAX_PAYLOAD_SIZE {
                    return Err("payload too large".to_string());
                }
                let frame_len = 24usize
                    .checked_add(length)
                    .ok_or_else(|| "payload too large".to_string())?;
                if unread >= frame_len {
                    let body_start = start + 24;
                    let body_end = start + frame_len;
                    let checksum = [
                        self.read_buf[start + 20],
                        self.read_buf[start + 21],
                        self.read_buf[start + 22],
                        self.read_buf[start + 23],
                    ];
                    let calc = sha256d(&self.read_buf[body_start..body_end]);
                    if checksum != calc[..4] {
                        return Err("invalid payload checksum".to_string());
                    }
                    let command = self.read_buf[start + 4..start + 16]
                        .iter()
                        .take_while(|byte| **byte != 0)
                        .map(|byte| *byte as char)
                        .collect::<String>();
                    let payload = self.read_buf[body_start..body_end].to_vec();
                    self.read_pos = body_end;
                    if self.read_pos == self.read_buf.len() {
                        self.read_buf.clear();
                        self.read_pos = 0;
                        if self.read_buf.capacity() > READ_BUF_SHRINK_THRESHOLD {
                            self.read_buf.shrink_to(READ_BUF_SHRINK_THRESHOLD);
                        }
                    } else if self.read_pos >= READ_BUF_COMPACT_THRESHOLD
                        && self.read_pos * 2 >= self.read_buf.len()
                    {
                        self.read_buf.copy_within(self.read_pos.., 0);
                        self.read_buf.truncate(self.read_buf.len() - self.read_pos);
                        self.read_pos = 0;
                    }
                    self.net_totals.add_recv(frame_len);
                    self.registry.note_recv(self.registry_id, frame_len);
                    return Ok((command, payload));
                }

                // Pre-reserve the full expected frame so large blocks avoid repeated reallocs.
                let needed = frame_len - unread;
                if self.read_buf.capacity() - self.read_buf.len()
                    < needed.min(READ_BUF_CHUNK_RESERVE)
                {
                    if self.read_pos > 0 {
                        self.read_buf.copy_within(self.read_pos.., 0);
                        self.read_buf.truncate(unread);
                        self.read_pos = 0;
                    }
                    self.read_buf.reserve(needed.max(READ_BUF_CHUNK_RESERVE));
                }
            } else if self.read_buf.capacity() - self.read_buf.len() < 16 * 1024 {
                if self.read_pos > 0 {
                    self.read_buf.copy_within(self.read_pos.., 0);
                    self.read_buf.truncate(unread);
                    self.read_pos = 0;
                }
                self.read_buf.reserve(READ_BUF_CHUNK_RESERVE);
            }

            let n = self
                .stream
                .read_buf(&mut self.read_buf)
                .await
                .map_err(|err| err.to_string())?;
            if n == 0 {
                return Err("unexpected eof".to_string());
            }
        }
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
            let (command, payload) = timeout_at(deadline, self.read_message())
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
                    self.registry.update_version(
                        self.registry_id,
                        self.remote_version,
                        self.remote_services,
                        self.remote_user_agent.clone(),
                        self.remote_height,
                    );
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

    pub fn remote_user_agent(&self) -> &str {
        &self.remote_user_agent
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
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

    pub async fn send_headers(&mut self, headers: &[BlockHeader]) -> Result<(), String> {
        let encoded: Vec<Vec<u8>> = headers.iter().map(|h| h.consensus_encode()).collect();
        let payload = build_headers_payload(&encoded);
        self.send_message("headers", &payload).await
    }

    pub async fn send_inv_blocks(
        &mut self,
        hashes: &[fluxd_consensus::Hash256],
    ) -> Result<(), String> {
        let payload = build_inv_payload(hashes, MSG_BLOCK);
        self.send_message("inv", &payload).await
    }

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

    pub async fn send_inv_tx(&mut self, hashes: &[fluxd_consensus::Hash256]) -> Result<(), String> {
        let payload = build_inv_payload(hashes, MSG_TX);
        self.send_message("inv", &payload).await
    }

    pub async fn send_feefilter(&mut self, fee_rate_per_kb: i64) -> Result<(), String> {
        let payload = build_feefilter_payload(fee_rate_per_kb);
        self.send_message("feefilter", &payload).await
    }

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

pub fn parse_addr(payload: &[u8]) -> Result<Vec<SocketAddr>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "addr count too large".to_string())?;
    if count > MAX_ADDR_RESULTS {
        return Err("addr count too large".to_string());
    }
    let mut addrs = Vec::with_capacity(decoder.bounded_capacity(count, 30));
    for _ in 0..count {
        let _time = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let _services = decoder.read_u64_le().map_err(|err| err.to_string())?;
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
        addrs.push(SocketAddr::new(ip, port));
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

pub fn build_addr_payload(addrs: &[SocketAddr], now: u32) -> Vec<u8> {
    let mut encoder = Encoder::new();
    encoder.write_varint(addrs.len() as u64);
    for addr in addrs {
        encoder.write_u32_le(now);
        encoder.write_u64_le(NODE_NETWORK);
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

/// Parses a BIP 155 `addrv2` message payload, returning routable IPv4/IPv6 `SocketAddr`s
/// while validating and skipping non-IP overlay network entries (Tor/I2P/CJDNS) per spec.
pub fn parse_addrv2(payload: &[u8]) -> Result<Vec<SocketAddr>, String> {
    let mut decoder = Decoder::new(payload);
    let count = decoder.read_varint().map_err(|err| err.to_string())?;
    let count = usize::try_from(count).map_err(|_| "addrv2 count too large".to_string())?;
    if count > MAX_ADDR_RESULTS {
        return Err("addrv2 count too large".to_string());
    }
    let mut addrs = Vec::with_capacity(decoder.bounded_capacity(count, 10));
    for _ in 0..count {
        let _time = decoder.read_u32_le().map_err(|err| err.to_string())?;
        let _services = decoder.read_varint().map_err(|err| err.to_string())?;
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
        let ip = match net_id {
            BIP155_NET_IPV4 => {
                let octets: [u8; 4] = addr_bytes
                    .try_into()
                    .map_err(|_| "invalid ipv4 length".to_string())?;
                IpAddr::V4(Ipv4Addr::from(octets))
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
                IpAddr::V6(ip6)
            }
            _ => continue,
        };
        if ip.is_unspecified() || ip.is_loopback() {
            continue;
        }
        addrs.push(SocketAddr::new(ip, port));
    }
    Ok(addrs)
}

/// Encodes IPv4/IPv6 peer addresses into a BIP 155 `addrv2` payload.
pub fn build_addrv2_payload(addrs: &[SocketAddr], now: u32) -> Vec<u8> {
    let mut encoder = Encoder::with_capacity(9 + addrs.len().saturating_mul(26));
    encoder.write_varint(addrs.len() as u64);
    for addr in addrs {
        encoder.write_u32_le(now);
        encoder.write_varint(NODE_NETWORK);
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
}

fn parse_version(payload: &[u8]) -> Result<VersionInfo, String> {
    let mut decoder = Decoder::new(payload);
    let version = decoder.read_i32_le().map_err(|err| err.to_string())?;
    let services = decoder.read_u64_le().map_err(|err| err.to_string())?;
    let _timestamp = decoder.read_i64_le().map_err(|err| err.to_string())?;
    read_net_addr(&mut decoder)?;
    read_net_addr(&mut decoder)?;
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
    let user_agent = String::from_utf8(ua_bytes).map_err(|err| err.to_string())?;
    let start_height = decoder.read_i32_le().map_err(|err| err.to_string())?;
    Ok(VersionInfo {
        version,
        services,
        nonce,
        user_agent,
        start_height,
    })
}

fn read_net_addr(decoder: &mut Decoder) -> Result<(), String> {
    let _services = decoder.read_u64_le().map_err(|err| err.to_string())?;
    let _ip = decoder.read_fixed::<16>().map_err(|err| err.to_string())?;
    let _port = decoder.read_bytes(2).map_err(|err| err.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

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
    fn build_version_payload_advertises_local_services() {
        let full = build_version_payload(100, true, NODE_NETWORK);
        let full_info = parse_version(&full).expect("parse full version");
        assert_eq!(full_info.services, NODE_NETWORK);

        let lite = build_version_payload(100, true, NODE_NETWORK_LIMITED);
        let lite_info = parse_version(&lite).expect("parse lite version");
        assert_eq!(lite_info.services, NODE_NETWORK_LIMITED);
        assert_eq!(lite_info.services & NODE_NETWORK, 0);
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
        assert_eq!(peer.read_pos, 0);
        assert!(peer.read_buf.is_empty());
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
}
