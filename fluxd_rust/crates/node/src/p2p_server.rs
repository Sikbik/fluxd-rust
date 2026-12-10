use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
use tokio::sync::broadcast;
use tokio::time::{timeout, Duration};

use crate::mempool;
use crate::p2p::{
    build_addr_payload, build_addrv2_payload, build_blocktxn_payload, build_cmpctblock_payload,
    build_cmpheaders_payload, build_headers_payload, build_inv_payload, parse_addr, parse_addrv2,
    parse_feefilter, parse_getblocktxn, parse_getheaders, parse_inv, parse_reject, parse_sendcmpct,
    Peer, PeerKind, MAX_CMPHEADERS_RESULTS, MSG_BLOCK, MSG_CMPCT_BLOCK, MSG_TX,
};
use crate::stats::MempoolMetrics;

const INBOUND_READ_TIMEOUT_SECS: u64 = 120;
const MAX_INBOUND_GETDATA: usize = 256;
const MAX_INBOUND_ADDR: usize = 1000;
const TX_GETDATA_BATCH: usize = 128;
const TX_KNOWN_CAP: usize = 50_000;
const MAX_INBOUND_TX_REQUEST: usize = 2048;
const INBOUND_RATE_WINDOW_SECS: u64 = 10;
const INBOUND_MAX_BYTES_SENT_PER_WINDOW: usize = 32 * 1024 * 1024;
const INBOUND_MAX_BYTES_RECV_PER_WINDOW: usize = 16 * 1024 * 1024;

struct InboundRateLimiter {
    window_start: Instant,
    bytes_sent: usize,
    bytes_recv: usize,
}

impl InboundRateLimiter {
    fn new() -> Self {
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

    fn note_recv(&mut self, bytes: usize) -> Result<(), String> {
        self.reset_if_needed();
        self.bytes_recv = self.bytes_recv.saturating_add(bytes);
        if self.bytes_recv > INBOUND_MAX_BYTES_RECV_PER_WINDOW {
            return Err("inbound peer rate limit exceeded (recv)".to_string());
        }
        Ok(())
    }

    fn note_send(&mut self, bytes: usize) -> Result<(), String> {
        self.reset_if_needed();
        self.bytes_sent = self.bytes_sent.saturating_add(bytes);
        if self.bytes_sent > INBOUND_MAX_BYTES_SENT_PER_WINDOW {
            return Err("inbound peer rate limit exceeded (send)".to_string());
        }
        Ok(())
    }
}

async fn send_message_limited(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    command: &str,
    payload: &[u8],
) -> Result<(), String> {
    limiter.note_send(payload.len().saturating_add(24))?;
    peer.send_message(command, payload).await
}

async fn send_inv_tx_limited(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    hashes: &[Hash256],
) -> Result<(), String> {
    let payload = build_inv_payload(hashes, MSG_TX);
    send_message_limited(peer, limiter, "inv", &payload).await
}

pub async fn serve_inbound_p2p<S: KeyValueStore + Send + Sync + 'static>(
    listener: TcpListener,
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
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
) -> Result<(), String> {
    let local_addr = listener.local_addr().ok();
    if let Some(addr) = local_addr {
        log_info!("P2P listening on {}", addr);
    } else {
        log_info!("P2P listening");
    }

    loop {
        let (stream, remote_addr) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                log_warn!("p2p accept failed: {err}");
                continue;
            }
        };

        let connections = net_totals.snapshot().connections;
        if connections >= max_connections {
            log_debug!(
                "Refusing inbound peer {}: maxconnections reached ({}/{})",
                remote_addr,
                connections,
                max_connections
            );
            drop(stream);
            continue;
        }

        let magic = params.message_start;
        let chainstate = Arc::clone(&chainstate);
        let params = Arc::clone(&params);
        let addr_book = Arc::clone(&addr_book);
        let peer_registry = Arc::clone(&peer_registry);
        let net_totals = Arc::clone(&net_totals);
        let mempool = Arc::clone(&mempool);
        let mempool_policy = Arc::clone(&mempool_policy);
        let mempool_metrics = Arc::clone(&mempool_metrics);
        let fee_estimator = Arc::clone(&fee_estimator);
        let flags = flags.clone();
        let tx_announce = tx_announce.clone();
        let block_announce = block_announce.clone();

        tokio::spawn(async move {
            if let Err(err) = handle_inbound_peer(
                stream,
                remote_addr,
                magic,
                chainstate,
                params,
                addr_book,
                peer_registry,
                net_totals,
                mempool,
                mempool_policy,
                mempool_metrics,
                fee_estimator,
                flags,
                tx_announce,
                block_announce,
            )
            .await
            {
                log_debug!("inbound peer {} closed: {err}", remote_addr);
            }
        });
    }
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
    magic: [u8; 4],
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
    peer_registry: Arc<crate::p2p::PeerRegistry>,
    net_totals: Arc<crate::p2p::NetTotals>,
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_policy: Arc<mempool::MempoolPolicy>,
    mempool_metrics: Arc<MempoolMetrics>,
    fee_estimator: Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: ValidationFlags,
    tx_announce: broadcast::Sender<Hash256>,
    block_announce: broadcast::Sender<Hash256>,
) -> Result<(), String> {
    let mut peer = Peer::from_inbound(
        stream,
        remote_addr,
        magic,
        PeerKind::Relay,
        peer_registry,
        net_totals,
    );

    let start_height = crate::start_height(chainstate.as_ref()).unwrap_or(0);
    let handshake = timeout(
        Duration::from_secs(crate::DEFAULT_HANDSHAKE_TIMEOUT_SECS),
        peer.handshake(start_height),
    )
    .await;
    match handshake {
        Ok(Ok(())) => {}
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
    let mut limiter = InboundRateLimiter::new();

    let _ = peer
        .send_feefilter(mempool_policy.min_relay_fee_per_kb)
        .await;

    let mut read_deadline =
        tokio::time::Instant::now() + Duration::from_secs(INBOUND_READ_TIMEOUT_SECS);
    loop {
        if peer.take_disconnect_request() {
            break;
        }

        tokio::select! {
            _ = tokio::time::sleep_until(read_deadline) => {
                return Err("peer read timed out".to_string());
            }
            msg = peer.read_message() => {
                let (command, payload) = msg?;
                read_deadline =
                    tokio::time::Instant::now() + Duration::from_secs(INBOUND_READ_TIMEOUT_SECS);
                limiter.note_recv(payload.len().saturating_add(24))?;

                handle_inbound_message(
                    &mut peer,
                    &mut limiter,
                    remote_addr,
                    &command,
                    &payload,
                    chainstate.as_ref(),
                    params.as_ref(),
                    addr_book.as_ref(),
                    mempool.as_ref(),
                    mempool_policy.as_ref(),
                    mempool_metrics.as_ref(),
                    fee_estimator.as_ref(),
                    &flags,
                    &tx_announce,
                    &mut known,
                    &mut requested,
                    &mut peer_fee_filter_per_kb,
                    &mut peer_prefers_headers,
                    &mut peer_wants_cmpct_hb,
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
async fn handle_inbound_message<S: KeyValueStore>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    remote_addr: SocketAddr,
    command: &str,
    payload: &[u8],
    chainstate: &ChainState<S>,
    params: &ChainParams,
    addr_book: &crate::AddrBook,
    mempool: &Mutex<mempool::Mempool>,
    mempool_policy: &mempool::MempoolPolicy,
    mempool_metrics: &MempoolMetrics,
    fee_estimator: &Mutex<crate::fee_estimator::FeeEstimator>,
    flags: &ValidationFlags,
    tx_announce: &broadcast::Sender<Hash256>,
    known: &mut HashSet<Hash256>,
    requested: &mut HashSet<Hash256>,
    peer_fee_filter_per_kb: &mut i64,
    peer_prefers_headers: &mut bool,
    peer_wants_cmpct_hb: &mut bool,
) -> Result<(), String> {
    match command {
        "ping" => send_message_limited(peer, limiter, "pong", payload).await?,
        "getaddr" => {
            let mut sample = addr_book.sample(MAX_INBOUND_ADDR);
            if sample.len() > MAX_INBOUND_ADDR {
                sample.truncate(MAX_INBOUND_ADDR);
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_secs() as u32)
                .unwrap_or(0);
            if peer.wants_addrv2() {
                let payload = build_addrv2_payload(&sample, now);
                send_message_limited(peer, limiter, "addrv2", &payload).await?;
            } else {
                let payload = build_addr_payload(&sample, now);
                send_message_limited(peer, limiter, "addr", &payload).await?;
            }
        }
        "addr" => {
            if let Ok(addrs) = parse_addr(payload) {
                let inserted = addr_book.insert_many(addrs);
                if inserted > 0 {
                    log_debug!(
                        "Addr discovery: learned {} addrs from {} (inbound)",
                        inserted,
                        remote_addr
                    );
                }
            }
        }
        "addrv2" => {
            if let Ok(addrs) = parse_addrv2(payload) {
                let inserted = addr_book.insert_many(addrs);
                if inserted > 0 {
                    log_debug!(
                        "Addr discovery: learned {} addrv2 addrs from {} (inbound)",
                        inserted,
                        remote_addr
                    );
                }
            }
        }
        "getheaders" => handle_getheaders(peer, limiter, chainstate, params, payload).await?,
        "sendheaders" => {
            *peer_prefers_headers = true;
        }
        "sendcmpct" => {
            if let Ok((announce, version)) = parse_sendcmpct(payload) {
                if version == 1 {
                    *peer_wants_cmpct_hb = announce;
                }
            }
        }
        "getblocktxn" => handle_getblocktxn(peer, limiter, chainstate, payload).await?,
        "inv" => handle_inv(peer, mempool, payload, known, requested).await?,
        "tx" => {
            handle_tx(
                peer,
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
            let txids = mempool_txids(mempool, TX_KNOWN_CAP, *peer_fee_filter_per_kb)?;
            for txid in &txids {
                let _ = touch_known(known, *txid);
            }
            send_inv_tx_limited(peer, limiter, &txids).await?;
        }
        "feefilter" => {
            if let Ok(filter) = parse_feefilter(payload) {
                *peer_fee_filter_per_kb = filter;
            }
        }
        "getdata" => handle_getdata(peer, limiter, chainstate, mempool, payload).await?,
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
        "version" => send_message_limited(peer, limiter, "verack", &[]).await?,
        _ => {}
    }
    Ok(())
}

async fn handle_inv(
    peer: &mut Peer,
    mempool: &Mutex<mempool::Mempool>,
    payload: &[u8],
    known: &mut HashSet<Hash256>,
    requested: &mut HashSet<Hash256>,
) -> Result<(), String> {
    let vectors = parse_inv(payload)?;
    let mut to_request = Vec::new();
    {
        let guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        for vector in vectors {
            if vector.inv_type != MSG_TX {
                continue;
            }
            let _ = touch_known(known, vector.hash);
            if guard.contains(&vector.hash) || guard.has_orphan(&vector.hash) {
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
    request_txids(peer, &to_request).await?;
    Ok(())
}

async fn handle_tx<S: KeyValueStore>(
    peer: &mut Peer,
    chainstate: &ChainState<S>,
    params: &ChainParams,
    mempool: &Mutex<mempool::Mempool>,
    mempool_policy: &mempool::MempoolPolicy,
    mempool_metrics: &MempoolMetrics,
    fee_estimator: &Mutex<crate::fee_estimator::FeeEstimator>,
    flags: &ValidationFlags,
    tx_announce: &broadcast::Sender<Hash256>,
    known: &mut HashSet<Hash256>,
    requested: &mut HashSet<Hash256>,
    payload: &[u8],
) -> Result<(), String> {
    let tx = Transaction::consensus_decode(payload).map_err(|err| err.to_string())?;
    let txid = tx.txid().map_err(|err| err.to_string())?;
    let raw = payload.to_vec();

    let mempool_prevouts = {
        let guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        if guard.contains(&txid) {
            let _ = touch_known(known, txid);
            let _ = requested.remove(&txid);
            return Ok(());
        }
        guard.prevouts_for_tx(&tx)
    };

    let entry = match mempool::build_mempool_entry(
        chainstate,
        &mempool_prevouts,
        params,
        flags,
        mempool_policy,
        tx,
        raw,
        true,
    ) {
        Ok(entry) => entry,
        Err(err) => {
            if err.kind == mempool::MempoolErrorKind::MissingInput {
                let _ = requested.remove(&txid);
                if let Ok(mut guard) = mempool.lock() {
                    guard.store_orphan(txid, payload.to_vec(), err.missing_inputs.clone(), true);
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
                    request_txids(peer, &to_request).await?;
                }
                return Ok(());
            }
            if err.kind == mempool::MempoolErrorKind::Internal {
                log_warn!(
                    "mempool reject {}: {}",
                    crate::stats::hash256_to_hex(&txid),
                    err
                );
            }
            mempool_metrics.note_relay_reject();
            return Ok(());
        }
    };

    let current_estimate = crate::current_fee_estimate(chainstate);
    let tx_info = crate::fee_estimator::MempoolTxInfo {
        txid,
        height: u32::try_from(entry.height.max(0)).unwrap_or(0),
        fee: entry.fee,
        size: entry.size(),
        starting_priority: entry.starting_priority(),
        was_clear_at_entry: entry.was_clear_at_entry,
    };
    let evicted_txids = {
        let mut guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        if guard.contains(&txid) {
            return Ok(());
        }
        match guard.insert(entry) {
            Ok(outcome) => {
                mempool_metrics.note_relay_accept();
                if outcome.evicted > 0 {
                    mempool_metrics.note_evicted(outcome.evicted, outcome.evicted_bytes);
                }
                outcome.evicted_txids
            }
            Err(err) => {
                if err.kind == mempool::MempoolErrorKind::Internal {
                    log_warn!(
                        "mempool insert failed {}: {}",
                        crate::stats::hash256_to_hex(&txid),
                        err
                    );
                }
                mempool_metrics.note_relay_reject();
                return Ok(());
            }
        }
    };
    if let Ok(mut estimator) = fee_estimator.lock() {
        estimator.process_transaction(tx_info, current_estimate);
        for txid in evicted_txids {
            estimator.remove_transaction(&txid);
        }
    }

    let _ = touch_known(known, txid);
    let _ = requested.remove(&txid);
    let _ = tx_announce.send(txid);

    let orphan_outcome = mempool::process_orphans_after_accept(
        chainstate,
        params,
        mempool,
        mempool_policy,
        flags,
        txid,
    );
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

async fn handle_getheaders<S: KeyValueStore>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    chainstate: &ChainState<S>,
    params: &ChainParams,
    payload: &[u8],
) -> Result<(), String> {
    let request = parse_getheaders(payload)?;
    let (tip_hash, tip_height) = match chainstate.best_header().map_err(|err| err.to_string())? {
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
        let payload = build_headers_payload(&[]);
        send_message_limited(peer, limiter, "headers", &payload).await?;
        return Ok(());
    }

    let latest_checkpoint = ChainState::<S>::latest_checkpoint_height(&params.consensus);
    let use_compact_headers =
        peer.remote_version() >= CMPHEADERS_VERSION && start_height < latest_checkpoint;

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
        let payload = build_cmpheaders_payload(&compact_headers);
        send_message_limited(peer, limiter, "cmpheaders", &payload).await?;
        return Ok(());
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

    let payload = build_headers_payload(&headers);
    send_message_limited(peer, limiter, "headers", &payload).await?;
    Ok(())
}

async fn handle_getdata<S: KeyValueStore>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    chainstate: &ChainState<S>,
    mempool: &Mutex<mempool::Mempool>,
    payload: &[u8],
) -> Result<(), String> {
    let invs = parse_inv(payload)?;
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
    chainstate: &ChainState<S>,
    payload: &[u8],
) -> Result<(), String> {
    const MAX_GETBLOCKTXN_DEPTH: i32 = 15;
    let req = parse_getblocktxn(payload)?;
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
            return Err("getblocktxn index out of bounds".to_string());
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

async fn request_txids(peer: &mut Peer, txids: &[Hash256]) -> Result<(), String> {
    for chunk in txids.chunks(TX_GETDATA_BATCH) {
        peer.send_getdata_txs(chunk).await?;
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
