//! Pure-Rust ZMTP v3.0 PUB server for Flux v9.1.0 realtime events.
//!
//! Wire-compatible with libzmq / pyzmq / zeromq.js SUB clients using NULL security
//! and Bitcoin/Flux's standard 3-frame multipart format: `[topic, payload, seq_u32_le]`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fluxd_consensus::Hash256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Notify, Semaphore};

const ZMTP_GREETING_LEN: usize = 64;
const ZMTP_CHANNEL_CAPACITY: usize = 4096;
pub const ZMTP_MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;
const MAX_SUBSCRIPTION_PREFIXES: usize = 64;
const MAX_ZMQ_SUBSCRIBERS: usize = 64;
const ZMTP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ZMTP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ZmqTopic {
    HashBlock,
    HashTx,
    RawBlock,
    RawTx,
    HashBlockHeight,
    ChainReorg,
    CheckedBlock,
    FluxnodeListDelta,
    FluxnodeStatus,
}

impl ZmqTopic {
    pub fn as_bytes(self) -> &'static [u8] {
        match self {
            ZmqTopic::HashBlock => b"hashblock",
            ZmqTopic::HashTx => b"hashtx",
            ZmqTopic::RawBlock => b"rawblock",
            ZmqTopic::RawTx => b"rawtx",
            ZmqTopic::HashBlockHeight => b"hashblockheight",
            ZmqTopic::ChainReorg => b"chainreorg",
            ZmqTopic::CheckedBlock => b"checkedblock",
            ZmqTopic::FluxnodeListDelta => b"fluxnodelistdelta",
            ZmqTopic::FluxnodeStatus => b"fluxnodestatus",
        }
    }

    pub fn rpc_type_name(self) -> &'static str {
        match self {
            ZmqTopic::HashBlock => "pubhashblock",
            ZmqTopic::HashTx => "pubhashtx",
            ZmqTopic::RawBlock => "pubrawblock",
            ZmqTopic::RawTx => "pubrawtx",
            ZmqTopic::HashBlockHeight => "pubhashblockheight",
            ZmqTopic::ChainReorg => "pubchainreorg",
            ZmqTopic::CheckedBlock => "pubcheckedblock",
            ZmqTopic::FluxnodeListDelta => "pubfluxnodelistdelta",
            ZmqTopic::FluxnodeStatus => "pubfluxnodestatus",
        }
    }
}

#[cfg(feature = "operator")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ZmqNotificationInfo {
    pub notification_type: &'static str,
    pub address: String,
    pub hwm: u32,
}

#[derive(Clone, Debug, Default)]
pub struct ZmqConfig {
    pub endpoints: HashMap<ZmqTopic, String>,
}

impl ZmqConfig {
    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    pub fn set(&mut self, topic: ZmqTopic, endpoint: String) {
        let trimmed = endpoint.trim();
        if !trimmed.is_empty() {
            self.endpoints.insert(topic, trimmed.to_string());
        }
    }
}

#[derive(Clone, Debug)]
struct ZmqEnvelope {
    topic: &'static [u8],
    payload: Arc<[u8]>,
    seq: u32,
}

impl ZmqEnvelope {
    fn queued_size(&self) -> usize {
        self.topic
            .len()
            .saturating_add(self.payload.len())
            .saturating_add(64)
    }
}

struct ZmqQueueInner {
    queue: VecDeque<(u64, ZmqEnvelope)>,
    queued_bytes: usize,
    next_id: u64,
    subscribers: usize,
    closed: bool,
}

/// Fan-out queue bounded by BOTH message count (`max_messages`) AND total queued payload bytes
/// (`max_bytes`, default 32 MiB) so slow/stalled `rawblock` subscribers cannot exhaust memory.
struct ZmqTopicBus {
    inner: Mutex<ZmqQueueInner>,
    notify: Notify,
    max_messages: usize,
    max_bytes: usize,
}

impl ZmqTopicBus {
    fn new(max_messages: usize, max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(ZmqQueueInner {
                queue: VecDeque::new(),
                queued_bytes: 0,
                next_id: 0,
                subscribers: 0,
                closed: false,
            }),
            notify: Notify::new(),
            max_messages: max_messages.max(1),
            max_bytes: max_bytes.max(1),
        })
    }

    fn publish(&self, env: ZmqEnvelope) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.closed || inner.subscribers == 0 {
            return;
        }
        let env_bytes = env.queued_size();
        while inner.queue.len() >= self.max_messages
            || (!inner.queue.is_empty()
                && inner.queued_bytes.saturating_add(env_bytes) > self.max_bytes)
        {
            if let Some((_, evicted)) = inner.queue.pop_front() {
                inner.queued_bytes = inner.queued_bytes.saturating_sub(evicted.queued_size());
            } else {
                break;
            }
        }
        let id = inner.next_id;
        inner.next_id = inner.next_id.saturating_add(1);
        inner.queued_bytes = inner.queued_bytes.saturating_add(env_bytes);
        inner.queue.push_back((id, env));
        drop(inner);
        self.notify.notify_waiters();
    }

    fn subscribe(self: &Arc<Self>) -> ZmqSubscriberRx {
        let next_read_id = if let Ok(mut inner) = self.inner.lock() {
            inner.subscribers = inner.subscribers.saturating_add(1);
            inner.next_id
        } else {
            0
        };
        ZmqSubscriberRx {
            bus: Arc::clone(self),
            next_read_id,
        }
    }

    fn close(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.closed = true;
            inner.queue.clear();
            inner.queued_bytes = 0;
        }
        self.notify.notify_waiters();
    }

    #[cfg(test)]
    fn queued_stats(&self) -> (usize, usize) {
        self.inner
            .lock()
            .map(|inner| (inner.queue.len(), inner.queued_bytes))
            .unwrap_or((0, 0))
    }
}

struct ZmqSubscriberRx {
    bus: Arc<ZmqTopicBus>,
    next_read_id: u64,
}

impl ZmqSubscriberRx {
    async fn recv(&mut self) -> Option<ZmqEnvelope> {
        loop {
            let notified = self.bus.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let inner = self.bus.inner.lock().ok()?;
                if let Some(&(front_id, _)) = inner.queue.front() {
                    if front_id > self.next_read_id {
                        self.next_read_id = front_id;
                    }
                    let offset = (self.next_read_id - front_id) as usize;
                    if let Some((_, env)) = inner.queue.get(offset) {
                        self.next_read_id = self.next_read_id.saturating_add(1);
                        return Some(env.clone());
                    }
                }
                if inner.closed {
                    return None;
                }
            }

            notified.await;
        }
    }
}

impl Drop for ZmqSubscriberRx {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.bus.inner.lock() {
            inner.subscribers = inner.subscribers.saturating_sub(1);
            if inner.subscribers == 0 {
                inner.queue.clear();
                inner.queued_bytes = 0;
            }
        }
    }
}

pub struct ZmqPublisher {
    senders: HashMap<ZmqTopic, Arc<ZmqTopicBus>>,
    sequences: HashMap<ZmqTopic, AtomicU32>,
    #[cfg(feature = "operator")]
    notifications: Vec<ZmqNotificationInfo>,
}

impl Drop for ZmqPublisher {
    fn drop(&mut self) {
        for bus in self.senders.values() {
            bus.close();
        }
    }
}

impl ZmqPublisher {
    /// Starts one ZMTP v3.0 TCP listener per unique endpoint configured in `config`
    /// without Tor/proxy loopback enforcement (for clearnet and unit tests).
    #[cfg(test)]
    pub async fn start(
        config: &ZmqConfig,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Option<Arc<Self>>, String> {
        Self::start_with_privacy(config, false, false, shutdown).await
    }

    /// Starts one ZMTP v3.0 TCP listener per unique endpoint configured in `config`, enforcing
    /// loopback-only literal IP binds when `privacy_mode` (`--tor`/`--proxy`) is active unless
    /// `allow_non_loopback` (`--allow-non-loopback-in-tor`) is explicitly set.
    pub async fn start_with_privacy(
        config: &ZmqConfig,
        privacy_mode: bool,
        allow_non_loopback: bool,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Option<Arc<Self>>, String> {
        if config.is_empty() {
            return Ok(None);
        }

        let warnings = validate_zmq_config_for_privacy(config, privacy_mode, allow_non_loopback)?;
        for warning in warnings {
            log_warn!("{warning}");
        }

        let mut by_addr: HashMap<SocketAddr, Vec<ZmqTopic>> = HashMap::new();
        for (&topic, raw_endpoint) in &config.endpoints {
            let addr = parse_zmq_tcp_endpoint_with_privacy(raw_endpoint, privacy_mode)?;
            by_addr.entry(addr).or_default().push(topic);
        }

        let mut senders = HashMap::new();
        let mut sequences = HashMap::new();
        #[cfg(feature = "operator")]
        let mut notifications = Vec::new();

        for (addr, topics) in by_addr {
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|err| format!("failed to bind ZMQ PUB on {addr}: {err}"))?;
            let bound = listener.local_addr().unwrap_or(addr);
            let address_str = format!("tcp://{bound}");
            let bus = ZmqTopicBus::new(ZMTP_CHANNEL_CAPACITY, ZMTP_MAX_QUEUED_BYTES);
            for topic in &topics {
                senders.insert(*topic, Arc::clone(&bus));
                sequences.insert(*topic, AtomicU32::new(0));
                #[cfg(feature = "operator")]
                notifications.push(ZmqNotificationInfo {
                    notification_type: topic.rpc_type_name(),
                    address: address_str.clone(),
                    hwm: ZMTP_CHANNEL_CAPACITY as u32,
                });
            }
            let shutdown_rx = shutdown.clone();
            log_info!(
                "ZMQ PUB listening on {address_str} ({} topic(s))",
                topics.len()
            );
            tokio::spawn(async move {
                run_zmq_listener(listener, bus, shutdown_rx).await;
            });
        }

        #[cfg(feature = "operator")]
        notifications.sort_by_key(|n| n.notification_type);
        Ok(Some(Arc::new(Self {
            senders,
            sequences,
            #[cfg(feature = "operator")]
            notifications,
        })))
    }

    #[cfg(feature = "operator")]
    pub fn notifications(&self) -> &[ZmqNotificationInfo] {
        &self.notifications
    }

    pub fn has_topic(&self, topic: ZmqTopic) -> bool {
        self.senders.contains_key(&topic)
    }

    fn publish_raw(&self, topic: ZmqTopic, payload: Vec<u8>) {
        let Some(bus) = self.senders.get(&topic) else {
            return;
        };
        let seq = self
            .sequences
            .get(&topic)
            .map(|c| c.fetch_add(1, Ordering::Relaxed))
            .unwrap_or(0);
        bus.publish(ZmqEnvelope {
            topic: topic.as_bytes(),
            payload: Arc::from(payload),
            seq,
        });
    }

    /// Publishes block-level events strictly after the block has been committed to chainstate.
    pub fn notify_block_committed(&self, hash: &Hash256, height: i32, raw_block: Option<&[u8]>) {
        if self.has_topic(ZmqTopic::HashBlock) {
            self.publish_raw(ZmqTopic::HashBlock, reverse_hash(hash).to_vec());
        }
        if self.has_topic(ZmqTopic::HashBlockHeight) {
            self.publish_raw(
                ZmqTopic::HashBlockHeight,
                encode_hashblockheight(hash, height).to_vec(),
            );
        }
        if self.has_topic(ZmqTopic::RawBlock) {
            if let Some(bytes) = raw_block {
                self.publish_raw(ZmqTopic::RawBlock, bytes.to_vec());
            }
        }
        if self.has_topic(ZmqTopic::CheckedBlock) {
            if let Some(bytes) = raw_block {
                self.publish_raw(ZmqTopic::CheckedBlock, bytes.to_vec());
            }
        }
    }

    /// Publishes transaction events (mempool acceptance or block confirmation).
    pub fn notify_tx(&self, txid: &Hash256, raw_tx: Option<&[u8]>) {
        if self.has_topic(ZmqTopic::HashTx) {
            self.publish_raw(ZmqTopic::HashTx, reverse_hash(txid).to_vec());
        }
        if self.has_topic(ZmqTopic::RawTx) {
            if let Some(bytes) = raw_tx {
                self.publish_raw(ZmqTopic::RawTx, bytes.to_vec());
            }
        }
    }

    /// Publishes a 108-byte `chainreorg` event matching C++ `fluxd` v9.1.0 PR #273.
    pub fn notify_chain_reorg(
        &self,
        old_tip: &Hash256,
        old_height: i32,
        new_tip: &Hash256,
        new_height: i32,
        fork_hash: &Hash256,
        fork_height: i32,
    ) {
        if self.has_topic(ZmqTopic::ChainReorg) {
            self.publish_raw(
                ZmqTopic::ChainReorg,
                encode_chainreorg(
                    old_tip,
                    old_height,
                    new_tip,
                    new_height,
                    fork_hash,
                    fork_height,
                )
                .to_vec(),
            );
        }
    }
}

/// Display-order (reversed) 32-byte hash matching Bitcoin/Flux ZMQ convention.
pub fn reverse_hash(hash: &Hash256) -> [u8; 32] {
    let mut out = *hash;
    out.reverse();
    out
}

/// Encodes `hashblockheight` payload (36 bytes): display-order hash (32) + LE u32 height (4).
pub fn encode_hashblockheight(hash: &Hash256, height: i32) -> [u8; 36] {
    let mut out = [0u8; 36];
    out[0..32].copy_from_slice(&reverse_hash(hash));
    out[32..36].copy_from_slice(&(height as u32).to_le_bytes());
    out
}

/// Encodes `chainreorg` payload (108 bytes) matching C++ PR #273:
/// `old_hash(32) + old_height(4) + new_hash(32) + new_height(4) + fork_hash(32) + fork_height(4)`.
pub fn encode_chainreorg(
    old_tip: &Hash256,
    old_height: i32,
    new_tip: &Hash256,
    new_height: i32,
    fork_hash: &Hash256,
    fork_height: i32,
) -> [u8; 108] {
    let mut out = [0u8; 108];
    out[0..32].copy_from_slice(&reverse_hash(old_tip));
    out[32..36].copy_from_slice(&(old_height as u32).to_le_bytes());
    out[36..68].copy_from_slice(&reverse_hash(new_tip));
    out[68..72].copy_from_slice(&(new_height as u32).to_le_bytes());
    out[72..104].copy_from_slice(&reverse_hash(fork_hash));
    out[104..108].copy_from_slice(&(fork_height as u32).to_le_bytes());
    out
}

#[allow(dead_code)]
pub fn parse_zmq_tcp_endpoint(raw: &str) -> Result<SocketAddr, String> {
    parse_zmq_tcp_endpoint_with_privacy(raw, false)
}

/// Parses a `tcp://host:port` ZMQ bind endpoint. When `privacy_mode` (`--tor`/`--proxy`) is
/// active, refuses OS hostname resolution so DNS lookups can never leak clearnet metadata.
pub fn parse_zmq_tcp_endpoint_with_privacy(
    raw: &str,
    privacy_mode: bool,
) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    let host_port = trimmed.strip_prefix("tcp://").ok_or_else(|| {
        format!("unsupported ZMQ endpoint '{trimmed}' (expected tcp://host:port)")
    })?;
    let host_port = if let Some(rest) = host_port.strip_prefix("*:") {
        format!("0.0.0.0:{rest}")
    } else {
        host_port.to_string()
    };
    if let Ok(addr) = host_port.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if privacy_mode {
        return Err(format!(
            "refusing hostname resolution for ZMQ endpoint '{trimmed}' while --tor/--proxy privacy mode is active; use a literal loopback IP such as tcp://127.0.0.1:<port> or tcp://[::1]:<port>"
        ));
    }
    host_port
        .to_socket_addrs()
        .map_err(|err| format!("invalid ZMQ TCP address '{trimmed}': {err}"))?
        .next()
        .ok_or_else(|| format!("unable to resolve ZMQ TCP address '{trimmed}'"))
}

/// Validates all configured ZMQ bind endpoints under `--tor`/`--proxy` privacy mode:
/// refuses hostname resolution and refuses non-loopback binds (including `tcp://*:port`)
/// unless `allow_non_loopback` (`--allow-non-loopback-in-tor`) is explicitly set.
pub fn validate_zmq_config_for_privacy(
    config: &ZmqConfig,
    privacy_mode: bool,
    allow_non_loopback: bool,
) -> Result<Vec<String>, String> {
    let mut warnings = Vec::new();
    for (&topic, raw_endpoint) in &config.endpoints {
        let addr = parse_zmq_tcp_endpoint_with_privacy(raw_endpoint, privacy_mode)?;
        let service = format!("--zmq{}", topic.rpc_type_name());
        if let Some(warn) = fluxd_p2p::service::validate_tor_service_bind(
            &service,
            addr,
            privacy_mode,
            allow_non_loopback,
        )? {
            warnings.push(warn);
        }
    }
    Ok(warnings)
}

async fn run_zmq_listener(
    listener: TcpListener,
    bus: Arc<ZmqTopicBus>,
    mut shutdown: watch::Receiver<bool>,
) {
    let conn_limit = Arc::new(Semaphore::new(MAX_ZMQ_SUBSCRIBERS));
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    bus.close();
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                            log_warn!("ZMQ subscriber connection limit ({MAX_ZMQ_SUBSCRIBERS}) reached");
                            drop(stream);
                            continue;
                        };
                        let bus_clone = Arc::clone(&bus);
                        let sub_shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(err) =
                                handle_zmtp_subscriber(stream, bus_clone, sub_shutdown).await
                            {
                                log_debug!("ZMQ subscriber closed: {err}");
                            }
                        });
                    }
                    Err(err) => {
                        log_warn!("ZMQ accept error: {err}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

fn zmtp_v3_greeting() -> [u8; ZMTP_GREETING_LEN] {
    let mut g = [0u8; ZMTP_GREETING_LEN];
    g[0] = 0xff;
    g[9] = 0x7f;
    g[10] = 3; // ZMTP major 3
    g[11] = 0; // ZMTP minor 0
    g[12..16].copy_from_slice(b"NULL");
    // g[32] = as-server (0 for NULL mechanism)
    g
}

fn encode_zmtp_frame(flags: u8, body: &[u8]) -> Vec<u8> {
    if body.len() <= 255 {
        let mut out = Vec::with_capacity(2 + body.len());
        out.push(flags);
        out.push(body.len() as u8);
        out.extend_from_slice(body);
        out
    } else {
        let mut out = Vec::with_capacity(9 + body.len());
        out.push(flags | 0x02); // LONG flag
        out.extend_from_slice(&(body.len() as u64).to_be_bytes());
        out.extend_from_slice(body);
        out
    }
}

fn encode_zmtp_ready_pub() -> Vec<u8> {
    // READY command: name length (5) + "READY" + property("Socket-Type", "PUB")
    let mut body = Vec::new();
    body.push(5);
    body.extend_from_slice(b"READY");
    let key = b"Socket-Type";
    let val = b"PUB";
    body.push(key.len() as u8);
    body.extend_from_slice(key);
    body.extend_from_slice(&(val.len() as u32).to_be_bytes());
    body.extend_from_slice(val);
    encode_zmtp_frame(0x04, &body) // 0x04 = COMMAND flag
}

async fn read_zmtp_frame<R: AsyncRead + Unpin>(stream: &mut R) -> Result<(u8, Vec<u8>), String> {
    let mut flag = [0u8; 1];
    stream
        .read_exact(&mut flag)
        .await
        .map_err(|err| err.to_string())?;
    let flags = flag[0];
    let len = if (flags & 0x02) != 0 {
        let mut buf = [0u8; 8];
        stream
            .read_exact(&mut buf)
            .await
            .map_err(|err| err.to_string())?;
        u64::from_be_bytes(buf) as usize
    } else {
        let mut buf = [0u8; 1];
        stream
            .read_exact(&mut buf)
            .await
            .map_err(|err| err.to_string())?;
        buf[0] as usize
    };
    if len > 64 * 1024 {
        return Err("zmtp control frame too large".to_string());
    }
    let mut body = vec![0u8; len];
    stream
        .read_exact(&mut body)
        .await
        .map_err(|err| err.to_string())?;
    Ok((flags, body))
}

fn topic_matches_subscriptions(topic: &[u8], subs: &HashSet<Vec<u8>>) -> bool {
    subs.iter().any(|prefix| topic.starts_with(prefix))
}

enum SubUpdate {
    Subscribe(Vec<u8>),
    Unsubscribe(Vec<u8>),
    Ping(Vec<u8>),
}

fn encode_zmtp_pong(context: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(5 + context.len());
    body.push(4);
    body.extend_from_slice(b"PONG");
    body.extend_from_slice(context);
    encode_zmtp_frame(0x04, &body)
}

fn parse_subscription_frame(flags: u8, body: &[u8]) -> Option<SubUpdate> {
    if (flags & 0x04) != 0 {
        // ZMTP v3.1 SUBSCRIBE / CANCEL / PING command frames
        if body.len() >= 10 && body[0] == 9 && &body[1..10] == b"SUBSCRIBE" {
            return Some(SubUpdate::Subscribe(body[10..].to_vec()));
        }
        if body.len() >= 7 && body[0] == 6 && &body[1..7] == b"CANCEL" {
            return Some(SubUpdate::Unsubscribe(body[7..].to_vec()));
        }
        // ZMTP v3.1 PING: [4, 'P', 'I', 'N', 'G', ttl_hi, ttl_lo, context...]
        if body.len() >= 7 && body[0] == 4 && &body[1..5] == b"PING" {
            let context = &body[7..body.len().min(7 + 16)];
            return Some(SubUpdate::Ping(context.to_vec()));
        }
        return None;
    }
    let (&kind, prefix) = body.split_first()?;
    if kind == 1 {
        Some(SubUpdate::Subscribe(prefix.to_vec()))
    } else if kind == 0 {
        Some(SubUpdate::Unsubscribe(prefix.to_vec()))
    } else {
        None
    }
}

async fn handle_zmtp_subscriber(
    mut stream: TcpStream,
    bus: Arc<ZmqTopicBus>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);

    // 1. Exchange ZMTP v3.0 NULL greeting and READY command under a bounded handshake timeout.
    tokio::time::timeout(ZMTP_HANDSHAKE_TIMEOUT, async {
        let greeting = zmtp_v3_greeting();
        stream
            .write_all(&greeting)
            .await
            .map_err(|err| err.to_string())?;
        let mut peer_greeting = [0u8; ZMTP_GREETING_LEN];
        stream
            .read_exact(&mut peer_greeting)
            .await
            .map_err(|err| err.to_string())?;
        if peer_greeting[0] != 0xff || peer_greeting[9] != 0x7f {
            return Err("invalid ZMTP greeting signature".to_string());
        }

        let ready = encode_zmtp_ready_pub();
        stream
            .write_all(&ready)
            .await
            .map_err(|err| err.to_string())?;
        let (flags, body) = read_zmtp_frame(&mut stream).await?;
        if (flags & 0x04) == 0 || body.len() < 6 || &body[1..6] != b"READY" {
            return Err("expected ZMTP READY command".to_string());
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "ZMTP handshake timed out".to_string())??;

    // Subscribe to the bounded bus only after READY completes so stalled/unauthenticated
    // sockets cannot hold backlogged channel receivers.
    let mut rx = bus.subscribe();

    // Split socket so frame reading is never cancelled mid-read by tokio::select!.
    let (mut read_half, mut write_half) = stream.into_split();
    let (sub_tx, mut sub_rx) = mpsc::channel::<SubUpdate>(64);
    let reader_task = tokio::spawn(async move {
        while let Ok((flags, body)) = read_zmtp_frame(&mut read_half).await {
            if let Some(update) = parse_subscription_frame(flags, &body) {
                if sub_tx.send(update).await.is_err() {
                    break;
                }
            }
        }
    });

    let mut subscriptions: HashSet<Vec<u8>> = HashSet::new();

    // 3. Process subscription updates and stream matching published multipart messages.
    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            update = sub_rx.recv() => {
                match update {
                    Some(SubUpdate::Subscribe(prefix)) => {
                        if subscriptions.len() < MAX_SUBSCRIPTION_PREFIXES {
                            subscriptions.insert(prefix);
                        }
                    }
                    Some(SubUpdate::Unsubscribe(prefix)) => {
                        subscriptions.remove(&prefix);
                    }
                    Some(SubUpdate::Ping(context)) => {
                        let pong = encode_zmtp_pong(&context);
                        let write_ok = tokio::time::timeout(
                            ZMTP_WRITE_TIMEOUT,
                            write_half.write_all(&pong),
                        )
                        .await
                        .is_ok_and(|res| res.is_ok());
                        if !write_ok {
                            break;
                        }
                    }
                    None => break, // Subscriber closed connection
                }
            }
            msg = rx.recv() => {
                match msg {
                    Some(env) => {
                        if !topic_matches_subscriptions(env.topic, &subscriptions) {
                            continue;
                        }
                        let mut wire = encode_zmtp_frame(0x01, env.topic); // MORE
                        wire.extend_from_slice(&encode_zmtp_frame(0x01, &env.payload)); // MORE
                        wire.extend_from_slice(&encode_zmtp_frame(0x00, &env.seq.to_le_bytes())); // FINAL
                        let write_ok = tokio::time::timeout(
                            ZMTP_WRITE_TIMEOUT,
                            write_half.write_all(&wire),
                        )
                        .await
                        .is_ok_and(|res| res.is_ok());
                        if !write_ok {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }
    reader_task.abort();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn encode_hashblockheight_and_chainreorg_match_cpp_pr273() {
        let mut h = [0u8; 32];
        h[0] = 0xaa;
        h[31] = 0xbb;
        let hbh = encode_hashblockheight(&h, 2_100_000);
        assert_eq!(hbh.len(), 36);
        assert_eq!(hbh[0], 0xbb);
        assert_eq!(hbh[31], 0xaa);
        assert_eq!(
            u32::from_le_bytes(hbh[32..36].try_into().unwrap()),
            2_100_000
        );

        let reorg = encode_chainreorg(&[0x11; 32], 100, &[0x22; 32], 102, &[0x33; 32], 99);
        assert_eq!(reorg.len(), 108);
        assert_eq!(&reorg[0..32], &[0x11; 32]);
        assert_eq!(u32::from_le_bytes(reorg[32..36].try_into().unwrap()), 100);
        assert_eq!(&reorg[36..68], &[0x22; 32]);
        assert_eq!(u32::from_le_bytes(reorg[68..72].try_into().unwrap()), 102);
        assert_eq!(&reorg[72..104], &[0x33; 32]);
        assert_eq!(u32::from_le_bytes(reorg[104..108].try_into().unwrap()), 99);
    }

    #[tokio::test]
    async fn zmtp_v3_pub_delivers_multipart_subscribed_events() {
        let probe = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = probe.local_addr().expect("addr");
        drop(probe);

        let mut cfg = ZmqConfig::default();
        cfg.set(ZmqTopic::HashBlockHeight, format!("tcp://{addr}"));
        cfg.set(ZmqTopic::ChainReorg, format!("tcp://{addr}"));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let publisher = ZmqPublisher::start(&cfg, shutdown_rx)
            .await
            .expect("start zmq")
            .expect("publisher");

        // Connect mock ZMTP v3.0 SUB client.
        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.set_nodelay(true).expect("nodelay");
        let mut server_greeting = [0u8; ZMTP_GREETING_LEN];
        tokio::time::timeout(
            Duration::from_secs(2),
            client.read_exact(&mut server_greeting),
        )
        .await
        .expect("greeting timeout")
        .expect("greeting");
        assert_eq!(server_greeting[0], 0xff);
        assert_eq!(server_greeting[10], 3);
        client
            .write_all(&zmtp_v3_greeting())
            .await
            .expect("send greeting");

        let (flags, body) =
            tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
                .await
                .expect("ready timeout")
                .expect("server ready");
        assert_eq!(flags & 0x04, 0x04);
        assert_eq!(&body[1..6], b"READY");
        client
            .write_all(&encode_zmtp_ready_pub())
            .await
            .expect("client ready");

        // Subscribe to "hashblockheight".
        let mut sub_body = vec![1u8];
        sub_body.extend_from_slice(b"hashblockheight");
        client
            .write_all(&encode_zmtp_frame(0x00, &sub_body))
            .await
            .expect("subscribe");
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Publish an unsubscribed topic (ignored) and a subscribed topic (delivered).
        publisher.notify_chain_reorg(&[1; 32], 10, &[2; 32], 11, &[3; 32], 9);
        publisher.notify_block_committed(&[0xab; 32], 42, None);

        let (f1, topic) =
            tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
                .await
                .expect("topic timeout")
                .expect("topic frame");
        let (f2, payload) =
            tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
                .await
                .expect("payload timeout")
                .expect("payload frame");
        let (f3, seq) = tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
            .await
            .expect("seq timeout")
            .expect("seq frame");
        assert_eq!(f1 & 0x01, 0x01);
        assert_eq!(f2 & 0x01, 0x01);
        assert_eq!(f3 & 0x01, 0x00);
        assert_eq!(topic, b"hashblockheight");
        assert_eq!(payload, encode_hashblockheight(&[0xab; 32], 42));
        assert_eq!(seq, 0u32.to_le_bytes());

        // ZMTP v3.1 PING should receive matching PONG with context echoed.
        let mut ping_body = vec![4, b'P', b'I', b'N', b'G', 0, 5];
        ping_body.extend_from_slice(b"ctx1");
        client
            .write_all(&encode_zmtp_frame(0x04, &ping_body))
            .await
            .expect("send ping");
        let (pf, pbody) =
            tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
                .await
                .expect("pong timeout")
                .expect("pong frame");
        assert_eq!(pf & 0x04, 0x04);
        assert_eq!(&pbody[..5], b"\x04PONG");
        assert_eq!(&pbody[5..], b"ctx1");

        // Hostname resolution in parse_zmq_tcp_endpoint.
        let localhost_addr =
            parse_zmq_tcp_endpoint("tcp://localhost:28332").expect("resolve localhost");
        assert_eq!(localhost_addr.port(), 28332);

        let _ = shutdown_tx.send(true);
    }

    #[tokio::test]
    async fn checkedblock_publishes_raw_serialized_block_bytes() {
        let probe = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = probe.local_addr().expect("addr");
        drop(probe);

        let mut cfg = ZmqConfig::default();
        cfg.set(ZmqTopic::CheckedBlock, format!("tcp://{addr}"));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let publisher = ZmqPublisher::start(&cfg, shutdown_rx)
            .await
            .expect("start zmq")
            .expect("publisher");

        let mut client = TcpStream::connect(addr).await.expect("connect");
        client.set_nodelay(true).expect("nodelay");
        let mut server_greeting = [0u8; ZMTP_GREETING_LEN];
        tokio::time::timeout(
            Duration::from_secs(2),
            client.read_exact(&mut server_greeting),
        )
        .await
        .expect("greeting timeout")
        .expect("greeting");
        client
            .write_all(&zmtp_v3_greeting())
            .await
            .expect("send greeting");
        let _ = tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
            .await
            .expect("ready timeout")
            .expect("server ready");
        client
            .write_all(&encode_zmtp_ready_pub())
            .await
            .expect("client ready");

        let mut sub_body = vec![1u8];
        sub_body.extend_from_slice(b"checkedblock");
        client
            .write_all(&encode_zmtp_frame(0x00, &sub_body))
            .await
            .expect("subscribe checkedblock");
        tokio::time::sleep(Duration::from_millis(30)).await;

        let block_hash = [0x42u8; 32];
        // Calling with raw_block=None must not emit a hash-only checkedblock event.
        publisher.notify_block_committed(&block_hash, 100, None);

        // Serialized raw block payload (>255 bytes to also exercise LONG ZMTP framing).
        let raw_block_bytes: Vec<u8> = (0..300u16).map(|i| (i & 0xff) as u8).collect();
        publisher.notify_block_committed(&block_hash, 101, Some(&raw_block_bytes));

        let (f1, topic) =
            tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
                .await
                .expect("topic timeout")
                .expect("topic frame");
        let (f2, payload) =
            tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
                .await
                .expect("payload timeout")
                .expect("payload frame");
        let (f3, seq) = tokio::time::timeout(Duration::from_secs(2), read_zmtp_frame(&mut client))
            .await
            .expect("seq timeout")
            .expect("seq frame");

        assert_eq!(f1 & 0x01, 0x01);
        assert_eq!(f2 & 0x01, 0x01);
        assert_eq!(f3 & 0x01, 0x00);
        assert_eq!(topic, b"checkedblock");
        assert_eq!(payload, raw_block_bytes);
        assert_eq!(seq, 0u32.to_le_bytes());

        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn zmq_privacy_mode_enforces_loopback_bind_and_refuses_hostnames() {
        let mut wildcard_cfg = ZmqConfig::default();
        wildcard_cfg.set(ZmqTopic::HashBlock, "tcp://*:28332".to_string());
        let err = validate_zmq_config_for_privacy(&wildcard_cfg, true, false)
            .expect_err("tcp://*:28332 must be refused in privacy mode");
        assert!(err.contains("non-loopback") || err.contains("wildcard"));
        // Explicit override allows wildcard/non-loopback literal binds.
        assert!(validate_zmq_config_for_privacy(&wildcard_cfg, true, true).is_ok());

        let mut any_ip_cfg = ZmqConfig::default();
        any_ip_cfg.set(ZmqTopic::RawBlock, "tcp://0.0.0.0:28332".to_string());
        assert!(validate_zmq_config_for_privacy(&any_ip_cfg, true, false).is_err());

        // Hostname resolution (including "localhost") is ALWAYS refused in privacy mode.
        let mut hostname_cfg = ZmqConfig::default();
        hostname_cfg.set(ZmqTopic::HashTx, "tcp://localhost:28332".to_string());
        let err_host = validate_zmq_config_for_privacy(&hostname_cfg, true, true)
            .expect_err("hostname must be refused in privacy mode even with non-loopback override");
        assert!(err_host.contains("hostname") || err_host.contains("literal"));

        // Literal IPv4 and IPv6 loopback binds are allowed in privacy mode.
        let mut loopback_cfg = ZmqConfig::default();
        loopback_cfg.set(ZmqTopic::HashBlock, "tcp://127.0.0.1:28332".to_string());
        loopback_cfg.set(ZmqTopic::RawTx, "tcp://[::1]:28333".to_string());
        assert!(validate_zmq_config_for_privacy(&loopback_cfg, true, false).is_ok());
    }

    #[tokio::test]
    async fn zmq_topic_bus_bounds_total_queued_bytes_and_evicts_oldest() {
        // Message cap is large (100), byte cap is small (1024 bytes).
        let bus = ZmqTopicBus::new(100, 1024);
        let mut rx = bus.subscribe();

        // Publish 10 envelopes of ~400 bytes each (total ~4000 bytes >> 1024 byte cap).
        for seq in 0u32..10 {
            bus.publish(ZmqEnvelope {
                topic: b"rawblock",
                payload: Arc::from(vec![seq as u8; 400]),
                seq,
            });
            let (count, bytes) = bus.queued_stats();
            assert!(
                bytes <= 1024,
                "queued bytes {bytes} exceeded cap 1024 (count={count})"
            );
        }
        let (final_count, final_bytes) = bus.queued_stats();
        assert!(final_count <= 2 && final_bytes <= 1024);

        // Slow subscriber receives the most recent surviving envelopes, not the evicted oldest ones.
        let first_received = rx.recv().await.expect("receive surviving envelope");
        assert!(
            first_received.seq >= 8,
            "expected oldest envelopes evicted, got seq {}",
            first_received.seq
        );
    }
}
