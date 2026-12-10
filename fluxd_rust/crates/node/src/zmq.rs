//! Pure-Rust ZMTP v3.0 PUB server for Flux v9.1.0 realtime events.
//!
//! Wire-compatible with libzmq / pyzmq / zeromq.js SUB clients using NULL security
//! and Bitcoin/Flux's standard 3-frame multipart format: `[topic, payload, seq_u32_le]`.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use fluxd_consensus::Hash256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};

const ZMTP_GREETING_LEN: usize = 64;
const ZMTP_CHANNEL_CAPACITY: usize = 4096;
const MAX_SUBSCRIPTION_PREFIXES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ZmqTopic {
    HashBlock,
    HashTx,
    RawBlock,
    RawTx,
    HashBlockHeight,
    ChainReorg,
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
        }
    }
}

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

pub struct ZmqPublisher {
    senders: HashMap<ZmqTopic, broadcast::Sender<ZmqEnvelope>>,
    sequences: HashMap<ZmqTopic, AtomicU32>,
    notifications: Vec<ZmqNotificationInfo>,
}

impl ZmqPublisher {
    /// Starts one ZMTP v3.0 TCP listener per unique endpoint configured in `config`.
    pub async fn start(
        config: &ZmqConfig,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Option<Arc<Self>>, String> {
        if config.is_empty() {
            return Ok(None);
        }

        let mut by_addr: HashMap<SocketAddr, Vec<ZmqTopic>> = HashMap::new();
        for (&topic, raw_endpoint) in &config.endpoints {
            let addr = parse_zmq_tcp_endpoint(raw_endpoint)?;
            by_addr.entry(addr).or_default().push(topic);
        }

        let mut senders = HashMap::new();
        let mut sequences = HashMap::new();
        let mut notifications = Vec::new();

        for (addr, topics) in by_addr {
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|err| format!("failed to bind ZMQ PUB on {addr}: {err}"))?;
            let bound = listener.local_addr().unwrap_or(addr);
            let address_str = format!("tcp://{bound}");
            let (tx, _) = broadcast::channel::<ZmqEnvelope>(ZMTP_CHANNEL_CAPACITY);
            for topic in &topics {
                senders.insert(*topic, tx.clone());
                sequences.insert(*topic, AtomicU32::new(0));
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
                run_zmq_listener(listener, tx, shutdown_rx).await;
            });
        }

        notifications.sort_by_key(|n| n.notification_type);
        Ok(Some(Arc::new(Self {
            senders,
            sequences,
            notifications,
        })))
    }

    pub fn notifications(&self) -> &[ZmqNotificationInfo] {
        &self.notifications
    }

    pub fn has_topic(&self, topic: ZmqTopic) -> bool {
        self.senders.contains_key(&topic)
    }

    fn publish_raw(&self, topic: ZmqTopic, payload: Vec<u8>) {
        let Some(tx) = self.senders.get(&topic) else {
            return;
        };
        let seq = self
            .sequences
            .get(&topic)
            .map(|c| c.fetch_add(1, Ordering::Relaxed))
            .unwrap_or(0);
        let _ = tx.send(ZmqEnvelope {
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

pub fn parse_zmq_tcp_endpoint(raw: &str) -> Result<SocketAddr, String> {
    let trimmed = raw.trim();
    let host_port = trimmed.strip_prefix("tcp://").ok_or_else(|| {
        format!("unsupported ZMQ endpoint '{trimmed}' (expected tcp://host:port)")
    })?;
    let host_port = if let Some(rest) = host_port.strip_prefix("*:") {
        format!("0.0.0.0:{rest}")
    } else {
        host_port.to_string()
    };
    host_port
        .parse::<SocketAddr>()
        .map_err(|err| format!("invalid ZMQ TCP address '{trimmed}': {err}"))
}

async fn run_zmq_listener(
    listener: TcpListener,
    tx: broadcast::Sender<ZmqEnvelope>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let rx = tx.subscribe();
                        let sub_shutdown = shutdown.clone();
                        tokio::spawn(async move {
                            if let Err(err) =
                                handle_zmtp_subscriber(stream, rx, sub_shutdown).await
                            {
                                log_debug!("ZMQ subscriber closed: {err}");
                            }
                        });
                    }
                    Err(err) => {
                        log_warn!("ZMQ accept error: {err}");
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
}

fn parse_subscription_frame(flags: u8, body: &[u8]) -> Option<SubUpdate> {
    if (flags & 0x04) != 0 {
        // ZMTP v3.1 SUBSCRIBE / CANCEL command frames
        if body.len() >= 10 && body[0] == 9 && &body[1..10] == b"SUBSCRIBE" {
            return Some(SubUpdate::Subscribe(body[10..].to_vec()));
        }
        if body.len() >= 7 && body[0] == 6 && &body[1..7] == b"CANCEL" {
            return Some(SubUpdate::Unsubscribe(body[7..].to_vec()));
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
    mut rx: broadcast::Receiver<ZmqEnvelope>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let _ = stream.set_nodelay(true);

    // 1. Exchange ZMTP v3.0 NULL greeting.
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

    // 2. Exchange READY commands.
    let ready = encode_zmtp_ready_pub();
    stream
        .write_all(&ready)
        .await
        .map_err(|err| err.to_string())?;
    let (flags, body) = read_zmtp_frame(&mut stream).await?;
    if (flags & 0x04) == 0 || body.len() < 6 || &body[1..6] != b"READY" {
        return Err("expected ZMTP READY command".to_string());
    }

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
                    None => break, // Subscriber closed connection
                }
            }
            msg = rx.recv() => {
                match msg {
                    Ok(env) => {
                        if !topic_matches_subscriptions(env.topic, &subscriptions) {
                            continue;
                        }
                        let mut wire = encode_zmtp_frame(0x01, env.topic); // MORE
                        wire.extend_from_slice(&encode_zmtp_frame(0x01, &env.payload)); // MORE
                        wire.extend_from_slice(&encode_zmtp_frame(0x00, &env.seq.to_le_bytes())); // FINAL
                        if write_half.write_all(&wire).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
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

        let _ = shutdown_tx.send(true);
    }
}
