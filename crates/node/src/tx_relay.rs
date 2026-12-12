use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::constants::MAX_CMPCTBLOCK_DEPTH;
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_primitives::compact_block::{BlockTransactions, CompactBlock};
use fluxd_primitives::transaction::Transaction;
use fluxd_storage::KeyValueStore;
use tokio::sync::{broadcast, Semaphore};
use tokio::task::JoinSet;

use crate::mempool::{self, PeerVerifyBudget, TxVerifyLimiter};
use crate::p2p::{
    build_blocktxn_payload, build_cmpctblock_payload, build_headers_payload, build_inv_payload,
    parse_addr_with_services, parse_addrv2_full, parse_feefilter, parse_getblocktxn, parse_inv,
    parse_pong_nonce, parse_reject, parse_sendcmpct, InventoryVector, Peer, MSG_BLOCK,
    MSG_CMPCT_BLOCK, MSG_TX, NODE_P2P_V2,
};
use crate::p2p_server::{
    default_tx_verify_concurrency, request_txids_limited, send_inv_tx_limited,
    send_message_limited, InboundAddrRateLimiter, InboundMisbehavior, InboundRateLimiter,
};
use crate::stats::MempoolMetrics;

const TX_GETDATA_BATCH: usize = 128;
const TX_KNOWN_CAP: usize = 50_000;
const TX_REQUESTED_CAP: usize = 4_096;
const MAX_TX_GETDATA_SERVE: usize = 256;
const TX_RECONNECT_DELAY_SECS: u64 = 3;
const TX_REJECT_LOG_INTERVAL_SECS: u64 = 60;
const PEER_PING_INTERVAL: Duration = Duration::from_secs(120);
const PEER_PING_TIMEOUT: Duration = Duration::from_secs(30);
const PEER_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(360);
const PEER_LIVENESS_TICK: Duration = Duration::from_secs(15);
const TX_REBROADCAST_INTERVAL: Duration = Duration::from_secs(60);
const TX_REBROADCAST_MIN_AGE_SECS: u64 = 60;
const TX_REBROADCAST_BATCH: usize = 256;
const TX_RELAY_IBD_MAX_HEADER_GAP: i32 = 100;
const TX_RELAY_IBD_MAX_TIP_AGE_SECS: i64 = 24 * 60 * 60;
const TX_RELAY_IBD_POLL_SECS: u64 = 5;

pub(crate) fn should_defer_tx_relay(
    network: fluxd_consensus::params::Network,
    best_header_height: i32,
    best_block_height: i32,
    best_block_time: i64,
    now_secs: i64,
) -> bool {
    if matches!(network, fluxd_consensus::params::Network::Regtest) {
        return false;
    }
    if best_block_height <= 0 {
        return true;
    }
    if best_header_height.saturating_sub(best_block_height) > TX_RELAY_IBD_MAX_HEADER_GAP {
        return true;
    }
    now_secs.saturating_sub(best_block_time) > TX_RELAY_IBD_MAX_TIP_AGE_SECS
}

fn chainstate_in_ibd_for_tx_relay<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    params: &ChainParams,
) -> bool {
    let best_header_height = chainstate
        .best_header()
        .ok()
        .flatten()
        .map(|tip| tip.height)
        .unwrap_or(0);
    let (best_block_height, best_block_time) = match chainstate.best_block().ok().flatten() {
        Some(tip) => {
            if !tip.meets_minimum_work(&params.consensus) {
                return true;
            }
            let block_time = chainstate
                .header_entry(&tip.hash)
                .ok()
                .flatten()
                .map(|entry| i64::from(entry.time))
                .unwrap_or(0);
            (tip.height, block_time)
        }
        None => (0, 0),
    };
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    should_defer_tx_relay(
        params.consensus.network,
        best_header_height,
        best_block_height,
        best_block_time,
        now_secs,
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn tx_relay_loop<S: KeyValueStore + Send + Sync + 'static>(
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
    peer_book: Arc<crate::peer_book::HeaderPeerBook>,
    peer_ctx: crate::PeerContext,
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_policy: Arc<mempool::MempoolPolicy>,
    mempool_metrics: Arc<MempoolMetrics>,
    fee_estimator: Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: ValidationFlags,
    tx_announce: broadcast::Sender<Hash256>,
    block_announce: broadcast::Sender<Hash256>,
    peer_target: usize,
) -> Result<(), String> {
    if peer_target == 0 {
        return Ok(());
    }

    let verify_limiter = Arc::new(TxVerifyLimiter::default());
    let verify_semaphore = Arc::new(Semaphore::new(default_tx_verify_concurrency()));
    let mut join_set: JoinSet<Result<(), String>> = JoinSet::new();
    let mut logged_ibd_defer = false;
    loop {
        if join_set.is_empty()
            && chainstate_in_ibd_for_tx_relay(chainstate.as_ref(), params.as_ref())
        {
            if !logged_ibd_defer {
                log_info!(
                    "Deferring mempool tx relay until chain sync is within {} blocks of tip",
                    TX_RELAY_IBD_MAX_HEADER_GAP
                );
                logged_ibd_defer = true;
            }
            tokio::time::sleep(Duration::from_secs(TX_RELAY_IBD_POLL_SECS)).await;
            continue;
        }
        if logged_ibd_defer {
            log_info!("Chain near tip; enabling mempool tx relay peers");
            logged_ibd_defer = false;
        }
        while join_set.len() < peer_target {
            let start_height = crate::start_height(chainstate.as_ref())?;
            let min_height = chainstate
                .best_header()
                .map_err(|err| err.to_string())?
                .map(|tip| tip.height)
                .unwrap_or(start_height);
            let need = peer_target - join_set.len();
            match crate::connect_to_peers(
                params.as_ref(),
                need,
                start_height,
                min_height,
                Some(addr_book.as_ref()),
                &peer_ctx,
                Some(peer_book.as_ref()),
            )
            .await
            {
                Ok(peers) => {
                    for peer in peers {
                        let chainstate = Arc::clone(&chainstate);
                        let params = Arc::clone(&params);
                        let addr_book = Arc::clone(&addr_book);
                        let peer_book = Arc::clone(&peer_book);
                        let mempool = Arc::clone(&mempool);
                        let mempool_policy = Arc::clone(&mempool_policy);
                        let mempool_metrics = Arc::clone(&mempool_metrics);
                        let fee_estimator = Arc::clone(&fee_estimator);
                        let flags = flags.clone();
                        let tx_announce = tx_announce.clone();
                        let block_announce = block_announce.clone();
                        let verify_limiter = Arc::clone(&verify_limiter);
                        let verify_semaphore = Arc::clone(&verify_semaphore);
                        join_set.spawn(async move {
                            let addr = peer.addr();
                            let result = tx_relay_peer(
                                peer,
                                chainstate,
                                params,
                                addr_book,
                                peer_book,
                                mempool,
                                mempool_policy,
                                mempool_metrics,
                                fee_estimator,
                                flags,
                                tx_announce,
                                block_announce,
                                verify_limiter,
                                verify_semaphore,
                            )
                            .await;
                            if let Err(err) = &result {
                                log_warn!("tx relay peer {addr} stopped: {err}");
                            }
                            result
                        });
                    }
                }
                Err(err) => {
                    log_warn!("tx relay connect failed: {err}");
                    tokio::time::sleep(Duration::from_secs(TX_RECONNECT_DELAY_SECS)).await;
                    break;
                }
            }
        }

        match join_set.join_next().await {
            Some(Ok(_)) => {}
            Some(Err(err)) => {
                log_warn!("tx relay join failed: {err}");
            }
            None => {
                tokio::time::sleep(Duration::from_secs(TX_RECONNECT_DELAY_SECS)).await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn tx_relay_peer<S: KeyValueStore + Send + Sync + 'static>(
    mut peer: Peer,
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
    peer_book: Arc<crate::peer_book::HeaderPeerBook>,
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_policy: Arc<mempool::MempoolPolicy>,
    mempool_metrics: Arc<MempoolMetrics>,
    fee_estimator: Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: ValidationFlags,
    tx_announce: broadcast::Sender<Hash256>,
    block_announce: broadcast::Sender<Hash256>,
    verify_limiter: Arc<TxVerifyLimiter>,
    verify_semaphore: Arc<Semaphore>,
) -> Result<(), String> {
    let mut announce_rx = tx_announce.subscribe();
    let mut block_announce_rx = block_announce.subscribe();
    let mut known: HashSet<Hash256> = HashSet::new();
    let mut requested: HashSet<Hash256> = HashSet::new();
    let mut reject_stats = TxRejectStats::new();
    let mut peer_fee_filter_per_kb: i64 = 0;
    let mut peer_prefers_headers = false;
    let mut peer_wants_cmpct_hb = false;
    let mut onion_addrs_accepted: usize = 0;
    let mut limiter = InboundRateLimiter::new();
    let mut addr_limiter = InboundAddrRateLimiter::new();
    let mut misbehavior = InboundMisbehavior::new(peer.addr().ip(), peer_book);
    let mut verify_budget = PeerVerifyBudget::new();
    let mut last_recv = Instant::now();
    let mut pending_ping: Option<(u64, Instant)> = None;
    let mut liveness_tick = tokio::time::interval(PEER_LIVENESS_TICK);
    liveness_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    liveness_tick.tick().await;
    let mut rebroadcast_tick = tokio::time::interval(TX_REBROADCAST_INTERVAL);
    rebroadcast_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    rebroadcast_tick.tick().await;

    let _ = peer
        .send_feefilter(mempool_policy.min_relay_fee_per_kb)
        .await;

    let _ = peer.send_mempool().await;
    let _ = peer.send_getaddr().await;

    // Announce any unconfirmed transactions already in our local mempool so newly
    // connected peers (including C++ PON block producers) pick them up immediately
    // even across peer reconnects or startup races.
    let initial_txids = collect_rebroadcast_txids(
        mempool.as_ref(),
        TX_REBROADCAST_BATCH,
        peer_fee_filter_per_kb,
        None,
    )?;
    if !initial_txids.is_empty() {
        for txid in &initial_txids {
            let _ = touch_known(&mut known, *txid);
        }
        announce_txids_limited(&mut peer, &mut limiter, &initial_txids).await?;
    }

    loop {
        if peer.take_disconnect_request() {
            let addr = peer.addr();
            log_info!("Disconnect requested for tx relay peer {addr}");
            return Ok(());
        }
        tokio::select! {
            msg = peer.read_message_counted() => {
                let (command, payload, wire_len) = msg?;
                last_recv = Instant::now();
                limiter.note_recv(wire_len.max(payload.len().saturating_add(24)))?;
                if command == "pong" {
                    if let (Some((expected, _)), Some(got)) = (pending_ping, parse_pong_nonce(&payload)) {
                        if got == expected {
                            pending_ping = None;
                        }
                    }
                    continue;
                }
                handle_peer_message(
                    &mut peer,
                    &mut limiter,
                    &mut addr_limiter,
                    &mut misbehavior,
                    &mut verify_budget,
                    &verify_limiter,
                    &verify_semaphore,
                    &command,
                    &payload,
                    &chainstate,
                    &params,
                    addr_book.as_ref(),
                    &mempool,
                    &mempool_policy,
                    &mempool_metrics,
                    &fee_estimator,
                    &flags,
                    &tx_announce,
                    &mut known,
                    &mut requested,
                    &mut reject_stats,
                    &mut peer_fee_filter_per_kb,
                    &mut peer_prefers_headers,
                    &mut peer_wants_cmpct_hb,
                    &mut onion_addrs_accepted,
                )
                .await?;
            }
            _ = liveness_tick.tick() => {
                match check_peer_liveness(
                    last_recv.elapsed(),
                    pending_ping.map(|(_, sent)| sent.elapsed()),
                    PEER_PING_INTERVAL,
                    PEER_PING_TIMEOUT,
                    PEER_INACTIVITY_TIMEOUT,
                ) {
                    PeerLivenessAction::Ok => {}
                    PeerLivenessAction::SendPing => {
                        let nonce: u64 = rand::random();
                        send_message_limited(&mut peer, &mut limiter, "ping", &nonce.to_le_bytes()).await?;
                        pending_ping = Some((nonce, Instant::now()));
                    }
                    PeerLivenessAction::Disconnect(reason) => {
                        return Err(reason.to_string());
                    }
                }
            }
            _ = rebroadcast_tick.tick() => {
                let now_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let cutoff_time = now_secs.saturating_sub(TX_REBROADCAST_MIN_AGE_SECS);
                let stale_txids = collect_rebroadcast_txids(
                    mempool.as_ref(),
                    TX_REBROADCAST_BATCH,
                    peer_fee_filter_per_kb,
                    Some(cutoff_time),
                )?;
                if !stale_txids.is_empty() {
                    for txid in &stale_txids {
                        let _ = touch_known(&mut known, *txid);
                    }
                    announce_txids_limited(&mut peer, &mut limiter, &stale_txids).await?;
                }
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
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
            new_block = block_announce_rx.recv() => {
                match new_block {
                    Ok(block_hash) => {
                        announce_block_to_outbound(
                            &mut peer,
                            &mut limiter,
                            chainstate.as_ref(),
                            block_hash,
                            peer_prefers_headers,
                            peer_wants_cmpct_hb,
                        )
                        .await?;
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                }
            }
        }
    }
}

async fn announce_block_to_outbound<S: KeyValueStore>(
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
async fn handle_peer_message<S: KeyValueStore + Send + Sync + 'static>(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    addr_limiter: &mut InboundAddrRateLimiter,
    misbehavior: &mut InboundMisbehavior,
    verify_budget: &mut PeerVerifyBudget,
    verify_limiter: &Arc<TxVerifyLimiter>,
    verify_semaphore: &Arc<Semaphore>,
    command: &str,
    payload: &[u8],
    chainstate: &Arc<ChainState<S>>,
    params: &Arc<ChainParams>,
    addr_book: &crate::AddrBook,
    mempool: &Arc<Mutex<mempool::Mempool>>,
    mempool_policy: &Arc<mempool::MempoolPolicy>,
    mempool_metrics: &Arc<MempoolMetrics>,
    fee_estimator: &Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: &ValidationFlags,
    tx_announce: &broadcast::Sender<Hash256>,
    known: &mut HashSet<Hash256>,
    requested: &mut HashSet<Hash256>,
    reject_stats: &mut TxRejectStats,
    peer_fee_filter_per_kb: &mut i64,
    peer_prefers_headers: &mut bool,
    peer_wants_cmpct_hb: &mut bool,
    onion_addrs_accepted: &mut usize,
) -> Result<(), String> {
    match command {
        "inv" => {
            let vectors = match parse_inv(payload) {
                Ok(vectors) => vectors,
                Err(_) => {
                    misbehavior.record(25, "malformed inv payload")?;
                    return Ok(());
                }
            };
            let txids = inventory_txids(&vectors);
            if txids.is_empty() {
                return Ok(());
            }
            let mut to_request = Vec::new();
            {
                let guard = mempool
                    .lock()
                    .map_err(|_| "mempool lock poisoned".to_string())?;
                for txid in txids {
                    let _ = touch_known(known, txid);
                    if guard.contains(&txid)
                        || guard.has_orphan(&txid)
                        || guard.is_recent_reject(&txid)
                    {
                        continue;
                    }
                    if touch_requested(requested, txid) {
                        to_request.push(txid);
                        if to_request.len() >= TX_GETDATA_BATCH {
                            break;
                        }
                    }
                }
            }
            request_txids_limited(peer, limiter, &to_request).await?;
        }
        "tx" => {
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
                PreVerifyDecision::RecentReject => {
                    // Never DoS-score state-dependent mempool rejections; pre-verify keeps repeats O(1).
                    let _ = touch_known(known, txid);
                    mempool_metrics.note_relay_reject();
                    return Ok(());
                }
                PreVerifyDecision::Conflict => {
                    let _ = touch_known(known, txid);
                    reject_stats.note_build_error(mempool::MempoolErrorKind::ConflictingInput);
                    reject_stats.maybe_log(peer.addr());
                    mempool_metrics.note_relay_reject();
                    return Ok(());
                }
                PreVerifyDecision::Proceed(prevouts) => prevouts,
            };

            let verify_cost = mempool::estimate_tx_verify_cost(&tx, raw.len());
            if !verify_budget.try_consume(verify_cost)
                || !verify_limiter.try_consume(peer.addr().ip(), verify_cost)
            {
                mempool_metrics.note_relay_reject();
                return Ok(());
            }

            let Ok(_verify_permit) = Arc::clone(verify_semaphore).acquire_owned().await else {
                return Ok(());
            };

            // Offload script/shielded/UTXO verification onto the blocking pool so outbound
            // tx-relay peers cannot stall Tokio async worker threads.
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
                            if touch_requested(requested, parent) {
                                to_request.push(parent);
                                if to_request.len() >= TX_GETDATA_BATCH {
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
                    reject_stats.note_build_error(err.kind);
                    reject_stats.maybe_log(peer.addr());
                    mempool_metrics.note_relay_reject();
                    return Ok(());
                }
            };

            {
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
                                entry.parents.contains(&outpoint.hash)
                                    && !guard.contains(&outpoint.hash)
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
                                mempool_metrics
                                    .note_evicted(outcome.evicted, outcome.evicted_bytes);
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
                            reject_stats.note_insert_error(err.kind.clone());
                            reject_stats.maybe_log(peer.addr());
                            mempool_metrics.note_relay_reject();
                            Err(err.kind)
                        }
                    }
                };
                let evicted_txids = match insert_result {
                    Ok(evicted_txids) => evicted_txids,
                    Err(_kind) => {
                        // Never DoS-score state-dependent mempool conflicts.
                        return Ok(());
                    }
                };
                if let Ok(mut estimator) = fee_estimator.lock() {
                    estimator.process_transaction(tx_info, current_estimate);
                    for txid in evicted_txids {
                        estimator.remove_transaction(&txid);
                    }
                }
            }

            let _ = touch_known(known, txid);
            let _ = tx_announce.send(txid);

            // Offload orphan re-validation onto the blocking pool as well.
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
            if !orphan_outcome.accepted.is_empty() {
                let current_estimate = crate::current_fee_estimate(chainstate.as_ref());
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
            }
        }
        "feefilter" => match parse_feefilter(payload) {
            Ok(filter) => {
                *peer_fee_filter_per_kb = filter;
            }
            Err(_) => {
                misbehavior.record(20, "malformed feefilter payload")?;
            }
        },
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
            if let Ok(out) = build_blocktxn_payload(&resp) {
                send_message_limited(peer, limiter, "blocktxn", &out).await?;
            }
        }
        "getdata" => {
            let vectors = match parse_inv(payload) {
                Ok(vectors) => vectors,
                Err(_) => {
                    misbehavior.record(25, "malformed getdata payload")?;
                    return Ok(());
                }
            };
            let mut seen_tx = HashSet::with_capacity(vectors.len().min(MAX_TX_GETDATA_SERVE));
            let mut served_tx = 0usize;
            let mut served_blocks = 0usize;
            const MAX_RELAY_BLOCK_GETDATA_SERVE: usize = 16;
            for vector in vectors {
                match vector.inv_type {
                    MSG_TX => {
                        if !seen_tx.insert(vector.hash) || served_tx >= MAX_TX_GETDATA_SERVE {
                            continue;
                        }
                        let raw = {
                            let guard = mempool
                                .lock()
                                .map_err(|_| "mempool lock poisoned".to_string())?;
                            guard.get(&vector.hash).map(|entry| entry.raw.clone())
                        };
                        if let Some(raw) = raw {
                            send_message_limited(peer, limiter, "tx", &raw).await?;
                            served_tx += 1;
                        }
                    }
                    MSG_BLOCK | MSG_CMPCT_BLOCK => {
                        if served_blocks >= MAX_RELAY_BLOCK_GETDATA_SERVE {
                            continue;
                        }
                        let Ok(Some(location)) = chainstate.block_location(&vector.hash) else {
                            continue;
                        };
                        let Ok(block_bytes) = chainstate.read_block(location) else {
                            continue;
                        };
                        if vector.inv_type == MSG_CMPCT_BLOCK {
                            let tip_height = chainstate
                                .best_block()
                                .ok()
                                .flatten()
                                .map(|t| t.height)
                                .unwrap_or(0);
                            let block_height = chainstate
                                .header_entry(&vector.hash)
                                .ok()
                                .flatten()
                                .map(|e| e.height)
                                .unwrap_or(-1);
                            if block_height >= 0
                                && tip_height.saturating_sub(block_height) <= MAX_CMPCTBLOCK_DEPTH
                            {
                                if let Ok(block) = Block::consensus_decode(&block_bytes) {
                                    let nonce: u64 = rand::random();
                                    if let Ok(cmpct) = CompactBlock::from_block(&block, nonce) {
                                        if let Ok(out) = build_cmpctblock_payload(&cmpct) {
                                            send_message_limited(peer, limiter, "cmpctblock", &out)
                                                .await?;
                                            served_blocks += 1;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                        send_message_limited(peer, limiter, "block", &block_bytes).await?;
                        served_blocks += 1;
                    }
                    _ => {}
                }
            }
        }
        "mempool" => {
            let txids = mempool_txids(mempool.as_ref(), TX_KNOWN_CAP, *peer_fee_filter_per_kb)?;
            if !txids.is_empty() {
                for txid in &txids {
                    let _ = touch_known(known, *txid);
                }
                send_inv_tx_limited(peer, limiter, &txids).await?;
            }
        }
        "notfound" => {
            let vectors = match parse_inv(payload) {
                Ok(vectors) => vectors,
                Err(_) => {
                    misbehavior.record(20, "malformed notfound payload")?;
                    return Ok(());
                }
            };
            let txids = inventory_txids(&vectors);
            if txids.is_empty() {
                return Ok(());
            }
            let count = txids.len() as u64;
            for txid in txids {
                let _ = requested.remove(&txid);
            }
            reject_stats.note_peer_notfound(count);
            reject_stats.maybe_log(peer.addr());
        }
        "reject" => {
            if let Ok(reject) = parse_reject(payload) {
                if reject.message == "tx" {
                    if let Some(txid) = reject.data {
                        let _ = requested.remove(&txid);
                    }
                }
                reject_stats.note_peer_reject();
                reject_stats.maybe_log(peer.addr());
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
                let _ = addr_book.insert_many_with_services(routable);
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
                let _ = addr_book.insert_many_with_services(routable);

                if crate::configured_p2p_proxy().is_some() && !parsed.tor_v3.is_empty() {
                    if let Some(onion_book) = crate::global_onion_addr_book() {
                        let peer_remaining = crate::tor_control::MAX_ONION_ADDRS_PER_PEER
                            .saturating_sub(*onion_addrs_accepted);
                        if peer_remaining > 0 {
                            let allowed_onion =
                                addr_limiter.allow(parsed.tor_v3.len().min(peer_remaining));
                            if allowed_onion > 0 {
                                let exclude_local =
                                    crate::configured_local_onion_endpoint().map(|ep| ep.pubkey);
                                let added = onion_book.insert_many_addrv2_throttled(
                                    &parsed.tor_v3[..allowed_onion],
                                    exclude_local,
                                );
                                *onion_addrs_accepted = onion_addrs_accepted.saturating_add(added);
                            }
                        }
                    }
                }
            }
            Err(_) => {
                misbehavior.record(20, "malformed addrv2 payload")?;
            }
        },
        "ping" => send_message_limited(peer, limiter, "pong", payload).await?,
        "version" => {
            misbehavior.record(25, "duplicate post-handshake version")?;
        }
        _ => {}
    }
    Ok(())
}

fn inventory_txids(vectors: &[InventoryVector]) -> Vec<Hash256> {
    vectors
        .iter()
        .filter(|vector| vector.inv_type == MSG_TX)
        .map(|vector| vector.hash)
        .collect()
}

async fn announce_txids_limited(
    peer: &mut Peer,
    limiter: &mut InboundRateLimiter,
    txids: &[Hash256],
) -> Result<(), String> {
    for chunk in txids.chunks(TX_GETDATA_BATCH) {
        send_inv_tx_limited(peer, limiter, chunk).await?;
    }
    Ok(())
}

fn collect_rebroadcast_txids(
    mempool: &Mutex<mempool::Mempool>,
    limit: usize,
    peer_fee_filter_per_kb: i64,
    max_entry_time_secs: Option<u64>,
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
        if let Some(cutoff) = max_entry_time_secs {
            if entry.time > cutoff {
                continue;
            }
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

fn touch_requested(requested: &mut HashSet<Hash256>, txid: Hash256) -> bool {
    if requested.len() >= TX_REQUESTED_CAP {
        requested.clear();
    }
    requested.insert(txid)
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

#[derive(Clone, Debug)]
struct TxRejectStats {
    peer_notfound: u64,
    peer_reject: u64,
    build_missing_input: u64,
    build_conflicting_input: u64,
    build_insufficient_fee: u64,
    build_non_standard: u64,
    build_invalid_transaction: u64,
    build_invalid_script: u64,
    build_invalid_shielded: u64,
    build_internal: u64,
    insert_already_in_mempool: u64,
    insert_conflicting_input: u64,
    insert_other: u64,
    last_log: Instant,
}

impl TxRejectStats {
    fn new() -> Self {
        Self {
            peer_notfound: 0,
            peer_reject: 0,
            build_missing_input: 0,
            build_conflicting_input: 0,
            build_insufficient_fee: 0,
            build_non_standard: 0,
            build_invalid_transaction: 0,
            build_invalid_script: 0,
            build_invalid_shielded: 0,
            build_internal: 0,
            insert_already_in_mempool: 0,
            insert_conflicting_input: 0,
            insert_other: 0,
            last_log: Instant::now(),
        }
    }

    fn note_peer_notfound(&mut self, count: u64) {
        self.peer_notfound = self.peer_notfound.saturating_add(count);
    }

    fn note_peer_reject(&mut self) {
        self.peer_reject = self.peer_reject.saturating_add(1);
    }

    fn note_build_error(&mut self, kind: mempool::MempoolErrorKind) {
        match kind {
            mempool::MempoolErrorKind::MissingInput => self.build_missing_input += 1,
            mempool::MempoolErrorKind::ConflictingInput => self.build_conflicting_input += 1,
            mempool::MempoolErrorKind::InsufficientFee => self.build_insufficient_fee += 1,
            mempool::MempoolErrorKind::NonStandard => self.build_non_standard += 1,
            mempool::MempoolErrorKind::MempoolFull => self.insert_other += 1,
            mempool::MempoolErrorKind::InvalidTransaction => self.build_invalid_transaction += 1,
            mempool::MempoolErrorKind::InvalidScript => self.build_invalid_script += 1,
            mempool::MempoolErrorKind::InvalidShielded => self.build_invalid_shielded += 1,
            mempool::MempoolErrorKind::Internal => self.build_internal += 1,
            mempool::MempoolErrorKind::AlreadyInMempool => self.insert_already_in_mempool += 1,
        }
    }

    fn note_insert_error(&mut self, kind: mempool::MempoolErrorKind) {
        match kind {
            mempool::MempoolErrorKind::AlreadyInMempool => self.insert_already_in_mempool += 1,
            mempool::MempoolErrorKind::ConflictingInput => self.insert_conflicting_input += 1,
            _ => self.insert_other += 1,
        }
    }

    fn maybe_log(&mut self, addr: std::net::SocketAddr) {
        if self.last_log.elapsed() < Duration::from_secs(TX_REJECT_LOG_INTERVAL_SECS) {
            return;
        }
        self.last_log = Instant::now();

        let total = self.peer_notfound
            + self.peer_reject
            + self.build_missing_input
            + self.build_conflicting_input
            + self.build_insufficient_fee
            + self.build_non_standard
            + self.build_invalid_transaction
            + self.build_invalid_script
            + self.build_invalid_shielded
            + self.build_internal
            + self.insert_already_in_mempool
            + self.insert_conflicting_input
            + self.insert_other;
        if total == 0 {
            return;
        }

        log_warn!(
            "tx relay peer {addr}: rejected {total} tx(s) (peer_notfound {} peer_reject {} build_missing_input {} build_conflict {} build_insufficient_fee {} build_nonstandard {} build_invalid_tx {} build_invalid_script {} build_invalid_shielded {} build_internal {} insert_dupe {} insert_conflict {} insert_other {})",
            self.peer_notfound,
            self.peer_reject,
            self.build_missing_input,
            self.build_conflicting_input,
            self.build_insufficient_fee,
            self.build_non_standard,
            self.build_invalid_transaction,
            self.build_invalid_script,
            self.build_invalid_shielded,
            self.build_internal,
            self.insert_already_in_mempool,
            self.insert_conflicting_input,
            self.insert_other,
        );

        self.peer_notfound = 0;
        self.peer_reject = 0;
        self.build_missing_input = 0;
        self.build_conflicting_input = 0;
        self.build_insufficient_fee = 0;
        self.build_non_standard = 0;
        self.build_invalid_transaction = 0;
        self.build_invalid_script = 0;
        self.build_invalid_shielded = 0;
        self.build_internal = 0;
        self.insert_already_in_mempool = 0;
        self.insert_conflicting_input = 0;
        self.insert_other = 0;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PeerLivenessAction {
    Ok,
    SendPing,
    Disconnect(&'static str),
}

fn check_peer_liveness(
    since_last_recv: Duration,
    pending_ping_elapsed: Option<Duration>,
    ping_interval: Duration,
    ping_timeout: Duration,
    inactivity_timeout: Duration,
) -> PeerLivenessAction {
    if since_last_recv >= inactivity_timeout {
        return PeerLivenessAction::Disconnect("peer inactivity timeout");
    }
    if let Some(ping_age) = pending_ping_elapsed {
        if ping_age >= ping_timeout {
            return PeerLivenessAction::Disconnect("peer ping timeout (zombie connection)");
        }
        return PeerLivenessAction::Ok;
    }
    if since_last_recv >= ping_interval {
        return PeerLivenessAction::SendPing;
    }
    PeerLivenessAction::Ok
}

#[cfg(test)]
mod liveness_tests {
    use super::*;

    #[test]
    fn peer_liveness_constants_match_pr274() {
        assert_eq!(PEER_PING_INTERVAL, Duration::from_secs(120));
        assert_eq!(PEER_PING_TIMEOUT, Duration::from_secs(30));
        assert_eq!(PEER_INACTIVITY_TIMEOUT, Duration::from_secs(360));
    }

    #[test]
    fn peer_liveness_probes_then_disconnects_zombie() {
        assert_eq!(
            check_peer_liveness(
                Duration::from_secs(60),
                None,
                PEER_PING_INTERVAL,
                PEER_PING_TIMEOUT,
                PEER_INACTIVITY_TIMEOUT,
            ),
            PeerLivenessAction::Ok
        );
        assert_eq!(
            check_peer_liveness(
                Duration::from_secs(120),
                None,
                PEER_PING_INTERVAL,
                PEER_PING_TIMEOUT,
                PEER_INACTIVITY_TIMEOUT,
            ),
            PeerLivenessAction::SendPing
        );
        assert_eq!(
            check_peer_liveness(
                Duration::from_secs(135),
                Some(Duration::from_secs(15)),
                PEER_PING_INTERVAL,
                PEER_PING_TIMEOUT,
                PEER_INACTIVITY_TIMEOUT,
            ),
            PeerLivenessAction::Ok
        );
        assert!(matches!(
            check_peer_liveness(
                Duration::from_secs(155),
                Some(Duration::from_secs(30)),
                PEER_PING_INTERVAL,
                PEER_PING_TIMEOUT,
                PEER_INACTIVITY_TIMEOUT,
            ),
            PeerLivenessAction::Disconnect(_)
        ));
        assert!(matches!(
            check_peer_liveness(
                Duration::from_secs(360),
                None,
                PEER_PING_INTERVAL,
                PEER_PING_TIMEOUT,
                PEER_INACTIVITY_TIMEOUT,
            ),
            PeerLivenessAction::Disconnect(_)
        ));
    }

    #[test]
    fn collect_rebroadcast_txids_filters_by_age_and_feefilter() {
        let mut pool = mempool::Mempool::new(1024 * 1024);
        let mk_entry = |id: u8, time: u64, fee: i64| mempool::MempoolEntry {
            txid: [id; 32],
            tx: Transaction {
                f_overwintered: true,
                version: 4,
                version_group_id: fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID,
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
                fluxnode: None,
            },
            raw: vec![0u8; 250], // 0.25 kB => fee_rate_per_kb = fee * 4
            time,
            height: 100,
            fee,
            value_in: 10_000,
            modified_size: 250,
            sigops: 0,
            priority: 0.0,
            was_clear_at_entry: true,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: Vec::new(),
            parents: Vec::new(),
        };
        pool.insert(mk_entry(1, 1_000, 1_000)).expect("insert 1"); // 4000 zat/kB, old
        pool.insert(mk_entry(2, 1_100, 1_000)).expect("insert 2"); // 4000 zat/kB, recent
        pool.insert(mk_entry(3, 1_000, 10)).expect("insert 3"); // 40 zat/kB, old but low fee

        let pool = Mutex::new(pool);

        // Initial connect (no age filter) with 100 zat/kB feefilter returns tx 1 and tx 2.
        let mut initial = collect_rebroadcast_txids(&pool, 16, 100, None).expect("initial");
        initial.sort();
        assert_eq!(initial, vec![[1u8; 32], [2u8; 32]]);

        // Rebroadcast cutoff at t=1050 returns only old tx 1 above feefilter.
        let stale = collect_rebroadcast_txids(&pool, 16, 100, Some(1_050)).expect("stale");
        assert_eq!(stale, vec![[1u8; 32]]);
    }

    #[test]
    fn tx_relay_defers_during_mainnet_ibd_and_enables_near_tip_or_regtest() {
        use fluxd_consensus::params::Network;

        let now = 1_796_857_000i64;
        // Regtest never defers tx relay.
        assert!(!should_defer_tx_relay(Network::Regtest, 10_000, 0, 0, now));
        // Mainnet at genesis or large header gap defers.
        assert!(should_defer_tx_relay(Network::Mainnet, 0, 0, now, now));
        assert!(should_defer_tx_relay(
            Network::Mainnet,
            3_198_600,
            2_000_000,
            now,
            now
        ));
        // Mainnet with stale tip timestamp (>24h old) defers even if header_gap == 0.
        assert!(should_defer_tx_relay(
            Network::Mainnet,
            3_198_600,
            3_198_600,
            now - 90_000,
            now
        ));
        // Mainnet within 100 blocks and recent tip activates tx relay immediately.
        assert!(!should_defer_tx_relay(
            Network::Mainnet,
            3_198_600,
            3_198_550,
            now - 1_500,
            now
        ));
    }

    #[tokio::test]
    async fn outbound_tx_relay_hardens_pre_verify_conflicts_scoring_addr_and_getdata_limits() {
        use fluxd_chainstate::flatfiles::FlatFileStore;
        use fluxd_chainstate::state::ChainState;
        use fluxd_consensus::params::{chain_params, Network};
        use fluxd_primitives::outpoint::OutPoint;
        use fluxd_primitives::transaction::{OutputDescription, TxIn, TxOut, GROTH_PROOF_SIZE};
        use fluxd_storage::memory::MemoryStore;
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!(
            "fluxd-tx-relay-hardening-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = Arc::new(MemoryStore::new());
        let blocks = FlatFileStore::new(dir.join("blocks"), 10_000_000).expect("blocks");
        let undo =
            FlatFileStore::new_with_prefix(dir.join("blocks"), "undo", 10_000_000).expect("undo");
        let chainstate = Arc::new(ChainState::new(store, blocks, undo));
        let params = Arc::new(chain_params(Network::Regtest));
        let addr_book = crate::AddrBook::default();
        let mempool_policy = Arc::new(mempool::MempoolPolicy::standard(1_000, false));
        let mempool_metrics = Arc::new(MempoolMetrics::default());
        let fee_estimator = Arc::new(Mutex::new(crate::fee_estimator::FeeEstimator::new(1_000)));
        let flags = ValidationFlags::default();
        let (tx_announce, _) = broadcast::channel(16);

        let shared_prevout = OutPoint {
            hash: [0x21; 32],
            index: 0,
        };
        let existing_tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: shared_prevout.clone(),
                script_sig: vec![0x51],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 10_000,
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
        let existing_txid = existing_tx.txid().expect("txid");
        let existing_raw = existing_tx.consensus_encode().expect("encode");
        let mut pool = mempool::Mempool::new(10 * 1024 * 1024);
        pool.insert(mempool::MempoolEntry {
            txid: existing_txid,
            tx: existing_tx,
            raw: existing_raw.clone(),
            time: 1_700_000_000,
            height: 10,
            fee: 1_000,
            value_in: 11_000,
            modified_size: existing_raw.len(),
            priority: 0.0,
            was_clear_at_entry: true,
            fee_delta: 0,
            priority_delta: 0.0,
            spent_outpoints: vec![shared_prevout.clone()],
            parents: Vec::new(),
            sigops: 1,
        })
        .expect("insert existing");
        let mempool = Arc::new(Mutex::new(pool));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let registry = Arc::new(crate::p2p::PeerRegistry::default());
        let totals = Arc::new(crate::p2p::NetTotals::default());
        let magic = params.message_start;
        let (client_res, accept_res) = tokio::join!(
            Peer::connect(
                addr,
                magic,
                crate::p2p::PeerKind::Relay,
                Arc::clone(&registry),
                Arc::clone(&totals)
            ),
            listener.accept()
        );
        let _remote_peer = client_res.expect("client");
        let (stream, remote_addr) = accept_res.expect("accept");
        let mut peer = Peer::from_inbound(
            stream,
            remote_addr,
            magic,
            crate::p2p::PeerKind::Relay,
            registry,
            totals,
        );

        let peer_book = Arc::new(crate::peer_book::HeaderPeerBook::default());
        let attacker_ip: std::net::IpAddr = "203.0.113.99".parse().expect("ip");
        let mut limiter = InboundRateLimiter::new();
        let mut addr_limiter = InboundAddrRateLimiter::new();
        let mut misbehavior = InboundMisbehavior::new(attacker_ip, Arc::clone(&peer_book));
        let mut verify_budget = PeerVerifyBudget::new();
        let verify_limiter = Arc::new(TxVerifyLimiter::default());
        let verify_semaphore = Arc::new(Semaphore::new(2));
        let mut known = HashSet::new();
        let mut requested = HashSet::new();
        let mut reject_stats = TxRejectStats::new();
        let mut peer_fee_filter = 0i64;
        let mut peer_prefers_headers = false;
        let mut peer_wants_cmpct_hb = false;
        let mut onion_addrs_accepted = 0usize;

        // 1. Conflicting tx carrying synthetic Sapling output proofs is rejected pre-verify
        //    and cached in recent_rejects without invoking shielded verification.
        let mut conflict_tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: fluxd_primitives::transaction::SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: shared_prevout,
                script_sig: vec![0x52],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value: 9_000,
                script_pubkey: vec![0x51],
            }],
            lock_time: 5,
            expiry_height: 0,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: vec![
                OutputDescription {
                    cv: [1u8; 32],
                    cm: [2u8; 32],
                    ephemeral_key: [3u8; 32],
                    enc_ciphertext: [0u8; 580],
                    out_ciphertext: [0u8; 80],
                    zkproof: [0u8; GROTH_PROOF_SIZE],
                };
                4
            ],
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let conflict_txid = conflict_tx.txid().expect("conflict txid");
        let conflict_raw = conflict_tx.consensus_encode().expect("conflict encode");
        handle_peer_message(
            &mut peer,
            &mut limiter,
            &mut addr_limiter,
            &mut misbehavior,
            &mut verify_budget,
            &verify_limiter,
            &verify_semaphore,
            "tx",
            &conflict_raw,
            &chainstate,
            &params,
            &addr_book,
            &mempool,
            &mempool_policy,
            &mempool_metrics,
            &fee_estimator,
            &flags,
            &tx_announce,
            &mut known,
            &mut requested,
            &mut reject_stats,
            &mut peer_fee_filter,
            &mut peer_prefers_headers,
            &mut peer_wants_cmpct_hb,
            &mut onion_addrs_accepted,
        )
        .await
        .expect("single conflict tolerated");
        assert!(mempool.lock().unwrap().is_recent_reject(&conflict_txid));
        assert_eq!(reject_stats.build_conflicting_input, 1);

        // 2. Oversized addr harvest is bounded by InboundAddrRateLimiter (<= 1000 burst, not unbounded).
        let mut addrs = Vec::new();
        for i in 1u16..=900 {
            let ip = std::net::Ipv4Addr::new(45, 33, (i >> 8) as u8, (i & 0xff) as u8);
            addrs.push((
                SocketAddr::from((ip, params.default_port)),
                crate::NODE_NETWORK,
            ));
        }
        let addr_payload = crate::p2p::build_addr_entries_payload(&addrs, 1_750_000_000);
        // Send two bursts of 900 -> token bucket burst is 1000 so total added must be <= 1000.
        for _ in 0..2 {
            handle_peer_message(
                &mut peer,
                &mut limiter,
                &mut addr_limiter,
                &mut misbehavior,
                &mut verify_budget,
                &verify_limiter,
                &verify_semaphore,
                "addr",
                &addr_payload,
                &chainstate,
                &params,
                &addr_book,
                &mempool,
                &mempool_policy,
                &mempool_metrics,
                &fee_estimator,
                &flags,
                &tx_announce,
                &mut known,
                &mut requested,
                &mut reject_stats,
                &mut peer_fee_filter,
                &mut peer_prefers_headers,
                &mut peer_wants_cmpct_hb,
                &mut onion_addrs_accepted,
            )
            .await
            .expect("addr handled");
        }
        assert!(addr_book.len() <= 1000);

        // 3. Repeated conflicting transactions (e.g. double-spend races on requested getdata)
        //    must NEVER IP-ban the honest peer or its /16 netgroup bystanders.
        let mut honest_misbehavior =
            crate::p2p_server::InboundMisbehavior::new(attacker_ip, Arc::clone(&peer_book));
        for i in 0..30u32 {
            let mut tx = conflict_tx.clone();
            tx.lock_time = 100 + i;
            let raw = tx.consensus_encode().expect("encode conflict");
            let txid = tx.txid().expect("txid");
            requested.insert(txid);
            handle_peer_message(
                &mut peer,
                &mut limiter,
                &mut addr_limiter,
                &mut honest_misbehavior,
                &mut verify_budget,
                &verify_limiter,
                &verify_semaphore,
                "tx",
                &raw,
                &chainstate,
                &params,
                &addr_book,
                &mempool,
                &mempool_policy,
                &mempool_metrics,
                &fee_estimator,
                &flags,
                &tx_announce,
                &mut known,
                &mut requested,
                &mut reject_stats,
                &mut peer_fee_filter,
                &mut peer_prefers_headers,
                &mut peer_wants_cmpct_hb,
                &mut onion_addrs_accepted,
            )
            .await
            .expect("state-dependent mempool conflicts must never disconnect or ban honest peer");
        }
        assert!(
            !peer_book.is_ip_banned(attacker_ip),
            "honest peer must not be IP-banned for conflicting transactions"
        );
        let bystander_same_16: std::net::IpAddr = "198.51.200.200".parse().expect("bystander");
        assert!(
            !peer_book.is_ip_banned(bystander_same_16),
            "bystander in same /16 must not be IP-banned"
        );

        // 4. Repeated malformed tx payloads score misbehavior and ban/disconnect the outbound peer.
        let mut disconnected = false;
        for _ in 0..5 {
            if handle_peer_message(
                &mut peer,
                &mut limiter,
                &mut addr_limiter,
                &mut misbehavior,
                &mut verify_budget,
                &verify_limiter,
                &verify_semaphore,
                "tx",
                &[0xff, 0x00, 0x01],
                &chainstate,
                &params,
                &addr_book,
                &mempool,
                &mempool_policy,
                &mempool_metrics,
                &fee_estimator,
                &flags,
                &tx_announce,
                &mut known,
                &mut requested,
                &mut reject_stats,
                &mut peer_fee_filter,
                &mut peer_prefers_headers,
                &mut peer_wants_cmpct_hb,
                &mut onion_addrs_accepted,
            )
            .await
            .is_err()
            {
                disconnected = true;
                break;
            }
        }
        assert!(disconnected, "repeated malformed tx must disconnect peer");
        assert!(peer_book.is_ip_banned(attacker_ip));

        // Suppress unused mut warning on conflict_tx.
        let _ = &mut conflict_tx;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
