//! Low-priority background AssumeUTXO validation runner for the daemon.
//!
//! When an AssumeUTXO snapshot is active (`AssumeUtxoStatus::ActiveValidating`), this module
//! drives [`BackgroundChainValidator`] in an isolated shadow store under
//! `<data_dir>/assumeutxo-verify/`, feeding historical blocks `0..=snapshot_height` from local
//! flatfiles when available or verified archival P2P peers (`NODE_NETWORK`, honoring fail-closed
//! Tor/SOCKS5 routing via `connect_to_peers`). Progress is persisted periodically and on graceful
//! shutdown without blocking tip sync, RPC serving, or mempool relay.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fluxd_chainstate::assumeutxo::{
    format_block_hash_hex, AssumeUtxoError, AssumeUtxoState, BackgroundChainValidator,
    BackgroundStepOutcome,
};
use fluxd_chainstate::flatfiles::FlatFileStore;
use fluxd_chainstate::state::{ChainState, ChainStateOptions};
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::params::ChainParams;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_storage::fjall::{FjallOptions, FjallStore};
use tokio::sync::{watch, Notify};

use crate::{
    build_genesis_block, connect_to_peers, fetch_blocks_on_peer_inner, AddrBook, Backend,
    HeaderPeerBook, Peer, PeerContext, Store, DEFAULT_MAX_FLATFILE_SIZE,
};

pub const ASSUMEUTXO_VERIFY_DIR: &str = "assumeutxo-verify";

const BG_BLOCK_BATCH: usize = 32;
const BG_PERSIST_INTERVAL: u32 = 100;
const BG_PROGRESS_LOG_INTERVAL: i32 = 5_000;
const BG_YIELD_DELAY: Duration = Duration::from_millis(20);
const BG_RETRY_MIN: Duration = Duration::from_secs(2);
const BG_RETRY_MAX: Duration = Duration::from_secs(30);

pub(crate) struct BackgroundVerifyConfig {
    pub primary_chainstate: Arc<ChainState<Store>>,
    pub primary_store: Arc<Store>,
    pub write_lock: Arc<Mutex<()>>,
    pub params: Arc<ChainParams>,
    pub flags: ValidationFlags,
    pub backend: Backend,
    pub data_dir: PathBuf,
    pub addr_book: Arc<AddrBook>,
    pub header_peer_book: Arc<HeaderPeerBook>,
    pub peer_ctx: PeerContext,
    pub shutdown_rx: watch::Receiver<bool>,
    pub activate_notify: Arc<Notify>,
}

fn shadow_fjall_options() -> FjallOptions {
    FjallOptions {
        cache_bytes: Some(64 * 1024 * 1024),
        write_buffer_bytes: Some(64 * 1024 * 1024),
        journal_bytes: Some(128 * 1024 * 1024),
        memtable_bytes: Some(8 * 1024 * 1024),
        flush_workers: Some(1),
        compaction_workers: Some(1),
        fsync_ms: Some(0),
        reset_columns: Vec::new(),
    }
}

fn open_shadow_chainstate(
    backend: Backend,
    verify_root: &std::path::Path,
) -> Result<ChainState<Store>, String> {
    let db_dir = verify_root.join("db");
    let blocks_dir = verify_root.join("blocks");
    fs::create_dir_all(&db_dir).map_err(|err| {
        format!(
            "failed to create AssumeUTXO verification db dir {}: {err}",
            db_dir.display()
        )
    })?;
    fs::create_dir_all(&blocks_dir).map_err(|err| {
        format!(
            "failed to create AssumeUTXO verification blocks dir {}: {err}",
            blocks_dir.display()
        )
    })?;

    let shadow_store = match backend {
        Backend::Memory => Arc::new(Store::memory()),
        Backend::Fjall => {
            let fjall = FjallStore::open_with_options(&db_dir, shadow_fjall_options())
                .map_err(|err| format!("failed to open AssumeUTXO shadow db: {err}"))?;
            Arc::new(Store::fjall(fjall))
        }
    };
    let blocks = FlatFileStore::new(&blocks_dir, DEFAULT_MAX_FLATFILE_SIZE)
        .map_err(|err| format!("failed to open AssumeUTXO shadow blocks flatfiles: {err}"))?;
    let undo = FlatFileStore::new_with_prefix(&blocks_dir, "undo", DEFAULT_MAX_FLATFILE_SIZE)
        .map_err(|err| format!("failed to open AssumeUTXO shadow undo flatfiles: {err}"))?;

    Ok(ChainState::new_with_utxo_cache_capacity_and_options(
        shadow_store,
        blocks,
        undo,
        50_000,
        ChainStateOptions::lite(),
    ))
}

fn load_local_block_bytes(
    primary: &ChainState<Store>,
    params: &ChainParams,
    height: i32,
    expected_hash: &Hash256,
) -> Option<Vec<u8>> {
    if let Ok(Some(location)) = primary.block_location(expected_hash) {
        if let Ok(bytes) = primary.read_block(location) {
            return Some(bytes);
        }
    }
    if let Ok(Some(bytes)) = primary.unconnected_block_bytes(expected_hash) {
        return Some(bytes);
    }
    if height == 0 {
        if let Ok(genesis) = build_genesis_block(params) {
            if genesis.header.hash() == *expected_hash {
                if let Ok(bytes) = genesis.consensus_encode() {
                    return Some(bytes);
                }
            }
        }
    }
    None
}

async fn wait_or_shutdown(duration: Duration, shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    if *shutdown_rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => *shutdown_rx.borrow(),
        _ = shutdown_rx.changed() => *shutdown_rx.borrow(),
    }
}

pub(crate) async fn assumeutxo_background_loop(mut cfg: BackgroundVerifyConfig) {
    let verify_root = cfg.data_dir.join(ASSUMEUTXO_VERIFY_DIR);

    loop {
        if *cfg.shutdown_rx.borrow() {
            return;
        }

        match cfg.primary_chainstate.assumeutxo_state() {
            Ok(Some(state)) => {
                if state.status.is_verified() {
                    log_info!(
                        "AssumeUTXO snapshot at height {} ({}) is verified.",
                        state.snapshot_height,
                        format_block_hash_hex(&state.snapshot_block_hash)
                    );
                    if verify_root.exists() {
                        let _ = fs::remove_dir_all(&verify_root);
                    }
                    return;
                }
                if let Some(reason) = state.status.mismatch_reason() {
                    log_error!(
                        "!!! CONSENSUS ALERT: AssumeUTXO snapshot at height {} previously failed background verification: {} !!!",
                        state.snapshot_height,
                        reason
                    );
                    return;
                }
                run_validation_session(&mut cfg, state, &verify_root).await;
                return;
            }
            Ok(None) => {
                tokio::select! {
                    _ = cfg.activate_notify.notified() => {}
                    changed = cfg.shutdown_rx.changed() => {
                        if changed.is_err() || *cfg.shutdown_rx.borrow() {
                            return;
                        }
                    }
                }
            }
            Err(err) => {
                log_warn!("AssumeUTXO background validator failed to read state: {err}");
                return;
            }
        }
    }
}

async fn run_validation_session(
    cfg: &mut BackgroundVerifyConfig,
    initial_state: AssumeUtxoState,
    verify_root: &std::path::Path,
) {
    let shadow = match open_shadow_chainstate(cfg.backend, verify_root) {
        Ok(shadow) => shadow,
        Err(err) => {
            log_error!("AssumeUTXO background validator could not initialize shadow store: {err}");
            return;
        }
    };

    let validator = match BackgroundChainValidator::new(
        Arc::clone(&cfg.primary_store),
        shadow,
        cfg.params.as_ref().clone(),
        cfg.flags.clone(),
        initial_state.clone(),
    ) {
        Ok(v) => v
            .with_write_lock(Arc::clone(&cfg.write_lock))
            .with_persist_interval(BG_PERSIST_INTERVAL),
        Err(err) => {
            log_warn!("AssumeUTXO background validator did not start: {err}");
            return;
        }
    };

    let resume_height = validator.next_height().unwrap_or(0);
    log_info!(
        "AssumeUTXO background validation started: verifying blocks {}..={} (snapshot {})",
        resume_height,
        initial_state.snapshot_height,
        format_block_hash_hex(&initial_state.snapshot_block_hash)
    );

    let mut validator_opt = Some(validator);
    let mut peer_opt: Option<Peer> = None;
    let mut retry_delay = BG_RETRY_MIN;
    let mut last_logged_height: i32 = resume_height.saturating_sub(1);

    loop {
        if *cfg.shutdown_rx.borrow() {
            if let Some(mut v) = validator_opt.take() {
                if let Err(err) = v.flush_progress() {
                    log_warn!("AssumeUTXO failed to flush progress on shutdown: {err}");
                }
            }
            return;
        }

        let (next_height, target_height, planned_hashes) = {
            let v = validator_opt.as_ref().expect("validator active");
            let next_h = match v.next_height() {
                Ok(h) => h,
                Err(err) => {
                    log_warn!("AssumeUTXO failed to read shadow tip: {err}");
                    if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                        break;
                    }
                    retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
                    continue;
                }
            };
            let target_h = v.state().snapshot_height;
            let end_h = next_h
                .saturating_add((BG_BLOCK_BATCH as i32) - 1)
                .min(target_h);
            let mut hashes = Vec::with_capacity(BG_BLOCK_BATCH);
            let mut missing_index = false;
            for h in next_h..=end_h {
                match v.expected_block_hash(h) {
                    Ok(Some(hash)) => hashes.push((h, hash)),
                    Ok(None) => {
                        log_error!(
                            "AssumeUTXO background validator missing height index entry at height {h}"
                        );
                        missing_index = true;
                        break;
                    }
                    Err(err) => {
                        log_warn!("AssumeUTXO height index lookup failed at height {h}: {err}");
                        missing_index = true;
                        break;
                    }
                }
            }
            if missing_index {
                if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                    break;
                }
                retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
                continue;
            }
            (next_h, target_h, hashes)
        };

        if planned_hashes.is_empty() && next_height > target_height {
            let mut v = validator_opt.take().expect("validator active");
            let join_res = tokio::task::spawn_blocking(move || {
                let res = v.finalize_if_complete();
                (v, res)
            })
            .await;
            if let Ok((v, Ok(Some(BackgroundStepOutcome::Verified { .. })))) = join_res {
                drop(v);
                if verify_root.exists() {
                    let _ = fs::remove_dir_all(verify_root);
                }
            }
            return;
        }

        // Resolve locally available blocks first; queue missing hashes for archival P2P fetch.
        let mut block_map: HashMap<Hash256, Vec<u8>> = HashMap::with_capacity(planned_hashes.len());
        let mut missing_hashes: Vec<Hash256> = Vec::new();
        for &(height, hash) in &planned_hashes {
            if let Some(bytes) =
                load_local_block_bytes(&cfg.primary_chainstate, &cfg.params, height, &hash)
            {
                block_map.insert(hash, bytes);
            } else {
                missing_hashes.push(hash);
            }
        }

        if !missing_hashes.is_empty() {
            if peer_opt.is_none() {
                match connect_to_peers(
                    cfg.params.as_ref(),
                    1,
                    next_height,
                    target_height.max(next_height.saturating_add(500)),
                    Some(cfg.addr_book.as_ref()),
                    &cfg.peer_ctx,
                    Some(cfg.header_peer_book.as_ref()),
                )
                .await
                {
                    Ok(mut peers) if !peers.is_empty() => {
                        peer_opt = Some(peers.remove(0));
                        retry_delay = BG_RETRY_MIN;
                    }
                    Ok(_) => {
                        if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                            break;
                        }
                        retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
                        continue;
                    }
                    Err(err) => {
                        log_warn!("AssumeUTXO background peer connect retrying: {err}");
                        if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                            break;
                        }
                        retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
                        continue;
                    }
                }
            }

            let peer = peer_opt.as_mut().expect("connected peer");
            let addr_harvest = Some((Arc::clone(&cfg.addr_book), cfg.params.default_port));
            match fetch_blocks_on_peer_inner(peer, vec![missing_hashes], 1, addr_harvest).await {
                Ok(fetched) => {
                    for (hash, received) in fetched {
                        block_map.insert(hash, received.bytes);
                    }
                    retry_delay = BG_RETRY_MIN;
                }
                Err(err) => {
                    log_warn!(
                        "AssumeUTXO background block fetch failed on {}: {err}",
                        peer.display_addr()
                    );
                    peer_opt = None;
                    if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                        break;
                    }
                    retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
                    continue;
                }
            }
        }

        // Assemble contiguous ordered batch from `next_height`.
        let mut ordered_batch: Vec<(i32, Hash256, Vec<u8>)> =
            Vec::with_capacity(planned_hashes.len());
        for &(height, hash) in &planned_hashes {
            if let Some(raw) = block_map.remove(&hash) {
                ordered_batch.push((height, hash, raw));
            } else {
                break;
            }
        }
        if ordered_batch.is_empty() {
            peer_opt = None;
            if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                break;
            }
            retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
            continue;
        }

        // Run CPU-intensive consensus validation on a blocking thread so async tip sync & RPC stay
        // responsive.
        let mut v = validator_opt.take().expect("validator active");
        let join_res = tokio::task::spawn_blocking(move || {
            let mut last_outcome: Option<BackgroundStepOutcome> = None;
            let mut batch_err: Option<AssumeUtxoError> = None;

            for (height, expected_hash, raw) in ordered_batch {
                let block = match Block::consensus_decode(&raw) {
                    Ok(block) => block,
                    Err(err) => {
                        batch_err = Some(AssumeUtxoError::BlockRejected {
                            height,
                            non_poisoning: true,
                            message: format!("invalid block encoding: {err}"),
                        });
                        break;
                    }
                };
                if block.header.hash() != expected_hash {
                    batch_err = Some(AssumeUtxoError::BlockRejected {
                        height,
                        non_poisoning: true,
                        message: format!(
                            "block hash mismatch from source (expected {}, got {})",
                            format_block_hash_hex(&expected_hash),
                            format_block_hash_hex(&block.header.hash())
                        ),
                    });
                    break;
                }
                match v.validate_next_block(&block, Some(&raw)) {
                    Ok(outcome) => {
                        let done = matches!(
                            outcome,
                            BackgroundStepOutcome::Verified { .. }
                                | BackgroundStepOutcome::Mismatch(_)
                        );
                        last_outcome = Some(outcome);
                        if done {
                            break;
                        }
                    }
                    Err(err) => {
                        batch_err = Some(err);
                        break;
                    }
                }
            }
            (v, last_outcome, batch_err)
        })
        .await;

        let (v, last_outcome, batch_err) = match join_res {
            Ok(tuple) => tuple,
            Err(err) => {
                log_error!("AssumeUTXO background validation worker panicked: {err}");
                return;
            }
        };

        if let Some(outcome) = last_outcome {
            match outcome {
                BackgroundStepOutcome::Verified { .. } => {
                    drop(v);
                    if verify_root.exists() {
                        if let Err(err) = fs::remove_dir_all(verify_root) {
                            log_warn!(
                                "AssumeUTXO verified cleanly, but failed to clean up {}: {err}",
                                verify_root.display()
                            );
                        }
                    }
                    return;
                }
                BackgroundStepOutcome::Mismatch(_) => {
                    drop(v);
                    return;
                }
                BackgroundStepOutcome::Validated {
                    height,
                    target_height,
                } => {
                    if height.saturating_sub(last_logged_height) >= BG_PROGRESS_LOG_INTERVAL {
                        let pct = v.state().progress() * 100.0;
                        log_info!(
                            "AssumeUTXO background validation progress: {}/{} ({:.2}%)",
                            height,
                            target_height,
                            pct
                        );
                        last_logged_height = height;
                    }
                }
            }
        }

        validator_opt = Some(v);

        if let Some(err) = batch_err {
            log_warn!("AssumeUTXO background batch error: {err}");
            peer_opt = None;
            if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                break;
            }
            retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
            continue;
        }

        if wait_or_shutdown(BG_YIELD_DELAY, &mut cfg.shutdown_rx).await {
            break;
        }
    }

    if let Some(mut v) = validator_opt.take() {
        let _ = v.flush_progress();
    }
}
