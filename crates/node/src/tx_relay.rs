use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::constants::MAX_CMPCTBLOCK_DEPTH;
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::{Block, BlockHeader};
use fluxd_primitives::compact_block::{BlockTransactions, CompactBlock};
use fluxd_primitives::transaction::Transaction;
use fluxd_storage::KeyValueStore;
use tokio::sync::broadcast;
use tokio::task::JoinSet;

use crate::mempool;
use crate::p2p::{
    build_blocktxn_payload, build_cmpctblock_payload, parse_feefilter, parse_getblocktxn,
    parse_inv, parse_pong_nonce, parse_reject, parse_sendcmpct, InventoryVector, Peer, MSG_BLOCK,
    MSG_CMPCT_BLOCK, MSG_TX,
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

fn should_defer_tx_relay(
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
pub async fn tx_relay_loop<S: KeyValueStore + 'static>(
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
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
                None,
            )
            .await
            {
                Ok(peers) => {
                    for peer in peers {
                        let chainstate = Arc::clone(&chainstate);
                        let params = Arc::clone(&params);
                        let addr_book = Arc::clone(&addr_book);
                        let mempool = Arc::clone(&mempool);
                        let mempool_policy = Arc::clone(&mempool_policy);
                        let mempool_metrics = Arc::clone(&mempool_metrics);
                        let fee_estimator = Arc::clone(&fee_estimator);
                        let flags = flags.clone();
                        let tx_announce = tx_announce.clone();
                        let block_announce = block_announce.clone();
                        join_set.spawn(async move {
                            let addr = peer.addr();
                            let result = tx_relay_peer(
                                peer,
                                chainstate,
                                params,
                                addr_book,
                                mempool,
                                mempool_policy,
                                mempool_metrics,
                                fee_estimator,
                                flags,
                                tx_announce,
                                block_announce,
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
async fn tx_relay_peer<S: KeyValueStore>(
    mut peer: Peer,
    chainstate: Arc<ChainState<S>>,
    params: Arc<ChainParams>,
    addr_book: Arc<crate::AddrBook>,
    mempool: Arc<Mutex<mempool::Mempool>>,
    mempool_policy: Arc<mempool::MempoolPolicy>,
    mempool_metrics: Arc<MempoolMetrics>,
    fee_estimator: Arc<Mutex<crate::fee_estimator::FeeEstimator>>,
    flags: ValidationFlags,
    tx_announce: broadcast::Sender<Hash256>,
    block_announce: broadcast::Sender<Hash256>,
) -> Result<(), String> {
    let mut announce_rx = tx_announce.subscribe();
    let mut block_announce_rx = block_announce.subscribe();
    let mut known: HashSet<Hash256> = HashSet::new();
    let mut requested: HashSet<Hash256> = HashSet::new();
    let mut reject_stats = TxRejectStats::new();
    let mut peer_fee_filter_per_kb: i64 = 0;
    let mut peer_prefers_headers = false;
    let mut peer_wants_cmpct_hb = false;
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
        announce_txids(&mut peer, &initial_txids).await?;
    }

    loop {
        if peer.take_disconnect_request() {
            let addr = peer.addr();
            log_info!("Disconnect requested for tx relay peer {addr}");
            return Ok(());
        }
        tokio::select! {
            msg = peer.read_message() => {
                let (command, payload) = msg?;
                last_recv = Instant::now();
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
                    &mut reject_stats,
                    &mut peer_fee_filter_per_kb,
                    &mut peer_prefers_headers,
                    &mut peer_wants_cmpct_hb,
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
                        peer.send_ping(nonce).await?;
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
                    announce_txids(&mut peer, &stale_txids).await?;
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
                            peer.send_inv_tx(&[txid]).await?;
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
                            return peer.send_message("cmpctblock", &payload).await;
                        }
                    }
                }
            }
        }
    }
    if peer_prefers_headers {
        if let Ok(Some(header_bytes)) = chainstate.block_header_bytes(&block_hash) {
            if let Ok(header) = BlockHeader::consensus_decode(&header_bytes) {
                return peer.send_headers(&[header]).await;
            }
        }
    }
    peer.send_inv_blocks(&[block_hash]).await
}

#[allow(clippy::too_many_arguments)]
async fn handle_peer_message<S: KeyValueStore>(
    peer: &mut Peer,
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
    reject_stats: &mut TxRejectStats,
    peer_fee_filter_per_kb: &mut i64,
    peer_prefers_headers: &mut bool,
    peer_wants_cmpct_hb: &mut bool,
) -> Result<(), String> {
    match command {
        "inv" => {
            let vectors = parse_inv(payload)?;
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
                    if guard.contains(&txid) || guard.has_orphan(&txid) {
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
            request_txids(peer, &to_request).await?;
        }
        "tx" => {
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
                            guard.store_orphan(
                                txid,
                                payload.to_vec(),
                                err.missing_inputs.clone(),
                                true,
                            );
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
                    reject_stats.note_build_error(err.kind);
                    reject_stats.maybe_log(peer.addr());
                    mempool_metrics.note_relay_reject();
                    return Ok(());
                }
            };

            {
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
                                mempool_metrics
                                    .note_evicted(outcome.evicted, outcome.evicted_bytes);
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
                            reject_stats.note_insert_error(err.kind);
                            reject_stats.maybe_log(peer.addr());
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
            if !orphan_outcome.accepted.is_empty() {
                let current_estimate = crate::current_fee_estimate(chainstate);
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
        "feefilter" => {
            if let Ok(filter) = parse_feefilter(payload) {
                *peer_fee_filter_per_kb = filter;
            }
        }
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
        "getblocktxn" => {
            if let Ok(req) = parse_getblocktxn(payload) {
                if let Ok(Some(loc)) = chainstate.block_location(&req.block_hash) {
                    if let Ok(block_bytes) = chainstate.read_block(loc) {
                        if let Ok(block) = Block::consensus_decode(&block_bytes) {
                            let mut txn = Vec::with_capacity(req.indexes.len());
                            let mut ok = true;
                            for &idx in &req.indexes {
                                if let Some(tx) = block.transactions.get(idx as usize) {
                                    txn.push(tx.clone());
                                } else {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok {
                                let resp = BlockTransactions {
                                    block_hash: req.block_hash,
                                    txn,
                                };
                                if let Ok(out) = build_blocktxn_payload(&resp) {
                                    peer.send_message("blocktxn", &out).await?;
                                }
                            }
                        }
                    }
                }
            }
        }
        "getdata" => {
            let vectors = parse_inv(payload)?;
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
                            peer.send_message("tx", &raw).await?;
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
                                            peer.send_message("cmpctblock", &out).await?;
                                            served_blocks += 1;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                        peer.send_message("block", &block_bytes).await?;
                        served_blocks += 1;
                    }
                    _ => {}
                }
            }
        }
        "mempool" => {
            let txids = mempool_txids(mempool, TX_KNOWN_CAP, *peer_fee_filter_per_kb)?;
            if !txids.is_empty() {
                for txid in &txids {
                    let _ = touch_known(known, *txid);
                }
                peer.send_inv_tx(&txids).await?;
            }
        }
        "notfound" => {
            let vectors = parse_inv(payload)?;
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
        "addr" => {
            let _ = crate::harvest_addr_payload(addr_book, payload, params.default_port);
        }
        "addrv2" => {
            let _ = crate::harvest_addrv2_payload(addr_book, payload, params.default_port);
        }
        "ping" => peer.send_message("pong", payload).await?,
        "version" => peer.send_message("verack", &[]).await?,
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

async fn request_txids(peer: &mut Peer, txids: &[Hash256]) -> Result<(), String> {
    for chunk in txids.chunks(TX_GETDATA_BATCH) {
        peer.send_getdata_txs(chunk).await?;
    }
    Ok(())
}

async fn announce_txids(peer: &mut Peer, txids: &[Hash256]) -> Result<(), String> {
    for chunk in txids.chunks(TX_GETDATA_BATCH) {
        peer.send_inv_tx(chunk).await?;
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
}
