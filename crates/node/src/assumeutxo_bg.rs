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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
/// Fail-closed deadline when AssumeUTXO background validation makes zero block progress
/// (e.g. a malicious snapshot pointing to unfetchable or missing historical blocks).
const BG_MAX_STALL_DURATION: Duration = Duration::from_secs(30 * 60);
const SHADOW_SNAPSHOT_MARKER: &str = "snapshot.meta";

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
    pub shutdown_tx: watch::Sender<bool>,
    pub shutdown_rx: watch::Receiver<bool>,
    pub activate_notify: Arc<Notify>,
    pub mismatch_detected: Arc<AtomicBool>,
    /// Optional override for the no-progress stall deadline (defaults to 30 minutes).
    pub max_stall_duration: Option<Duration>,
}

fn trigger_mismatch_fail_closed(cfg: &BackgroundVerifyConfig, snapshot_height: i32, reason: &str) {
    cfg.mismatch_detected.store(true, Ordering::SeqCst);
    log_error!(
        "!!! CONSENSUS ALERT: AssumeUTXO background verification detected a state mismatch at height {}: {}. \
         Triggering fail-closed node shutdown and refusing to serve untrusted chainstate. \
         Operator action required: wipe ONLY `db/`, `blocks/`, and `assumeutxo-verify/` \
         (preserve `wallet.dat`, `pq_vault.json`, `ssp_vault.json`, and `flux.conf`) \
         and re-sync from genesis or a verified snapshot. !!!",
        snapshot_height,
        reason
    );
    let _ = cfg.shutdown_tx.send(true);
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

fn expected_shadow_marker(state: &AssumeUtxoState) -> String {
    format!(
        "{}:{}:{}",
        state.snapshot_height,
        format_block_hash_hex(&state.snapshot_block_hash),
        fluxd_chainstate::snapshot::format_sha256_hex(&state.snapshot_file_sha256),
    )
}

fn open_shadow_chainstate(
    backend: Backend,
    verify_root: &std::path::Path,
    state: &AssumeUtxoState,
) -> Result<ChainState<Store>, String> {
    let expected_marker = expected_shadow_marker(state);
    let marker_path = verify_root.join(SHADOW_SNAPSHOT_MARKER);
    if verify_root.exists() {
        let matches = fs::read_to_string(&marker_path)
            .map(|raw| raw.trim() == expected_marker)
            .unwrap_or(false);
        if !matches {
            log_warn!(
                "Resetting stale AssumeUTXO verification directory {} before validating snapshot at height {}",
                verify_root.display(),
                state.snapshot_height
            );
            fs::remove_dir_all(verify_root).map_err(|err| {
                format!(
                    "failed to reset stale AssumeUTXO verification dir {}: {err}",
                    verify_root.display()
                )
            })?;
        }
    }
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
    fs::write(&marker_path, format!("{expected_marker}\n")).map_err(|err| {
        format!(
            "failed to write AssumeUTXO shadow marker {}: {err}",
            marker_path.display()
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
    let mut state_retry_delay = BG_RETRY_MIN;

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
                    trigger_mismatch_fail_closed(&cfg, state.snapshot_height, reason);
                    return;
                }
                run_validation_session(&mut cfg, state, &verify_root).await;
                return;
            }
            Ok(None) => {
                state_retry_delay = BG_RETRY_MIN;
                tokio::select! {
                    _ = cfg.activate_notify.notified() => {}
                    changed = cfg.shutdown_rx.changed() => {
                        if changed.is_err() || *cfg.shutdown_rx.borrow() {
                            return;
                        }
                    }
                }
            }
            Err(err) if err.is_transient() => {
                log_warn!(
                    "AssumeUTXO background validator hit transient error reading state (retrying in {}s): {err}",
                    state_retry_delay.as_secs()
                );
                if wait_or_shutdown(state_retry_delay, &mut cfg.shutdown_rx).await {
                    return;
                }
                state_retry_delay = state_retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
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
    let mut init_retry_delay = BG_RETRY_MIN;
    let shadow = loop {
        if *cfg.shutdown_rx.borrow() {
            return;
        }
        match open_shadow_chainstate(cfg.backend, verify_root, &initial_state) {
            Ok(shadow) => break shadow,
            Err(err) => {
                log_warn!(
                    "AssumeUTXO background validator could not initialize shadow store (retrying in {}s): {err}",
                    init_retry_delay.as_secs()
                );
                if wait_or_shutdown(init_retry_delay, &mut cfg.shutdown_rx).await {
                    return;
                }
                init_retry_delay = init_retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
            }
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

    let max_stall = cfg.max_stall_duration.unwrap_or(BG_MAX_STALL_DURATION);
    let min_retry = BG_RETRY_MIN.min(max_stall.max(Duration::from_millis(20)));
    let max_retry = BG_RETRY_MAX.min(max_stall.max(Duration::from_millis(50)));
    let mut validator_opt = Some(validator);
    let mut peer_opt: Option<Peer> = None;
    let mut retry_delay = min_retry;
    let mut last_logged_height: i32 = resume_height.saturating_sub(1);
    let mut last_progress = Instant::now();

    let escalate_if_stalled =
        |cfg: &BackgroundVerifyConfig,
         validator_opt: &mut Option<BackgroundChainValidator<Store, Store>>,
         last_progress: Instant,
         max_stall: Duration,
         target_height: i32,
         reason: &str|
         -> bool {
            if last_progress.elapsed() < max_stall {
                return false;
            }
            let full_reason = format!(
                "background validation stalled without progress for {}s: {reason}",
                last_progress.elapsed().as_secs()
            );
            if let Some(mut v) = validator_opt.take() {
                let _ = v.record_stall_mismatch(full_reason.clone());
            }
            trigger_mismatch_fail_closed(cfg, target_height, &full_reason);
            true
        };

    loop {
        if *cfg.shutdown_rx.borrow() {
            if let Some(mut v) = validator_opt.take() {
                if let Err(err) = v.flush_progress() {
                    log_warn!("AssumeUTXO failed to flush progress on shutdown: {err}");
                }
            }
            return;
        }

        let plan_result = {
            let v = validator_opt.as_ref().expect("validator active");
            let target_h = v.state().snapshot_height;
            match v.next_height() {
                Err(err) => Err((target_h, format!("failed to read shadow tip: {err}"))),
                Ok(next_h) => {
                    let end_h = next_h
                        .saturating_add((BG_BLOCK_BATCH as i32) - 1)
                        .min(target_h);
                    let mut hashes = Vec::with_capacity(BG_BLOCK_BATCH);
                    let mut missing_reason: Option<String> = None;
                    for h in next_h..=end_h {
                        match v.expected_block_hash(h) {
                            Ok(Some(hash)) => hashes.push((h, hash)),
                            Ok(None) => {
                                log_error!(
                                    "AssumeUTXO background validator missing height index entry at height {h}"
                                );
                                missing_reason =
                                    Some(format!("missing height index entry at height {h}"));
                                break;
                            }
                            Err(err) => {
                                log_warn!(
                                    "AssumeUTXO height index lookup failed at height {h}: {err}"
                                );
                                missing_reason = Some(format!(
                                    "height index lookup failed at height {h}: {err}"
                                ));
                                break;
                            }
                        }
                    }
                    match missing_reason {
                        Some(reason) => Err((target_h, reason)),
                        None => Ok((next_h, target_h, hashes)),
                    }
                }
            }
        };
        let (next_height, target_height, planned_hashes) = match plan_result {
            Ok(tuple) => tuple,
            Err((target_h, reason)) => {
                if escalate_if_stalled(
                    cfg,
                    &mut validator_opt,
                    last_progress,
                    max_stall,
                    target_h,
                    &reason,
                ) {
                    return;
                }
                if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                    break;
                }
                retry_delay = retry_delay.saturating_mul(2).min(max_retry);
                continue;
            }
        };

        if planned_hashes.is_empty() && next_height > target_height {
            let mut v = validator_opt.take().expect("validator active");
            let join_res = tokio::task::spawn_blocking(move || {
                let res = v.finalize_if_complete();
                (v, res)
            })
            .await;
            match join_res {
                Ok((v, Ok(Some(BackgroundStepOutcome::Verified { .. })))) => {
                    drop(v);
                    if verify_root.exists() {
                        let _ = fs::remove_dir_all(verify_root);
                    }
                    return;
                }
                Ok((v, Ok(Some(BackgroundStepOutcome::Mismatch(reason))))) => {
                    let snapshot_height = v.state().snapshot_height;
                    drop(v);
                    trigger_mismatch_fail_closed(cfg, snapshot_height, &reason);
                    return;
                }
                Ok((v, Ok(Some(BackgroundStepOutcome::Validated { .. })))) | Ok((v, Ok(None))) => {
                    validator_opt = Some(v);
                    continue;
                }
                Ok((v, Err(err))) if err.is_transient() => {
                    log_warn!(
                        "AssumeUTXO finalization hit transient storage/I/O error (retrying in {}s): {err}",
                        retry_delay.as_secs()
                    );
                    validator_opt = Some(v);
                    if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                        break;
                    }
                    retry_delay = retry_delay.saturating_mul(2).min(BG_RETRY_MAX);
                    continue;
                }
                Ok((v, Err(err))) => {
                    log_warn!("AssumeUTXO finalization failed: {err}");
                    drop(v);
                    return;
                }
                Err(err) => {
                    log_error!("AssumeUTXO finalization worker panicked: {err}");
                    return;
                }
            }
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
                        retry_delay = min_retry;
                    }
                    Ok(_) => {
                        let stall_reason = format!(
                            "no archival peer able to supply snapshot ancestor block at height {next_height}"
                        );
                        if escalate_if_stalled(
                            cfg,
                            &mut validator_opt,
                            last_progress,
                            max_stall,
                            target_height,
                            &stall_reason,
                        ) {
                            return;
                        }
                        if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                            break;
                        }
                        retry_delay = retry_delay.saturating_mul(2).min(max_retry);
                        continue;
                    }
                    Err(err) => {
                        log_warn!("AssumeUTXO background peer connect retrying: {err}");
                        let stall_reason = format!(
                            "peer connect failed while fetching block {next_height}: {err}"
                        );
                        if escalate_if_stalled(
                            cfg,
                            &mut validator_opt,
                            last_progress,
                            max_stall,
                            target_height,
                            &stall_reason,
                        ) {
                            return;
                        }
                        if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                            break;
                        }
                        retry_delay = retry_delay.saturating_mul(2).min(max_retry);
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
                    let stall_reason = format!(
                        "archival peer could not serve snapshot ancestor block {next_height}: {err}"
                    );
                    if escalate_if_stalled(
                        cfg,
                        &mut validator_opt,
                        last_progress,
                        max_stall,
                        target_height,
                        &stall_reason,
                    ) {
                        return;
                    }
                    if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                        break;
                    }
                    retry_delay = retry_delay.saturating_mul(2).min(max_retry);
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
            let stall_reason = format!(
                "snapshot ancestor block at height {next_height} could not be fetched from any peer"
            );
            if escalate_if_stalled(
                cfg,
                &mut validator_opt,
                last_progress,
                max_stall,
                target_height,
                &stall_reason,
            ) {
                return;
            }
            if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                break;
            }
            retry_delay = retry_delay.saturating_mul(2).min(max_retry);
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
                BackgroundStepOutcome::Mismatch(reason) => {
                    let snapshot_height = v.state().snapshot_height;
                    drop(v);
                    trigger_mismatch_fail_closed(cfg, snapshot_height, &reason);
                    return;
                }
                BackgroundStepOutcome::Validated {
                    height,
                    target_height,
                } => {
                    retry_delay = min_retry;
                    last_progress = Instant::now();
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
            if err.is_transient() {
                log_warn!(
                    "AssumeUTXO background validation hit transient storage/I/O error (retrying in {}s): {err}",
                    retry_delay.as_secs()
                );
            } else {
                log_warn!("AssumeUTXO background batch error: {err}");
                peer_opt = None;
            }
            let stall_reason = format!("repeated batch failure: {err}");
            if escalate_if_stalled(
                cfg,
                &mut validator_opt,
                last_progress,
                max_stall,
                target_height,
                &stall_reason,
            ) {
                return;
            }
            if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                break;
            }
            retry_delay = retry_delay.saturating_mul(2).min(max_retry);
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use fluxd_chainstate::assumeutxo::{
        activate_assumeutxo_snapshot, AssumeUtxoState, AssumeUtxoStatus,
    };
    use fluxd_chainstate::flatfiles::FlatFileStore;
    use fluxd_chainstate::snapshot::format_sha256_hex;
    use fluxd_chainstate::state::{ChainState, ChainStateOptions};
    use fluxd_chainstate::validation::ValidationFlags;
    use fluxd_consensus::params::{chain_params, Network};
    use fluxd_consensus::rewards::block_subsidy;
    use fluxd_consensus::upgrades::UpgradeIndex;
    use fluxd_primitives::block::{Block, BlockHeader};
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
    use fluxd_storage::{Column, WriteBatch};
    use tokio::sync::{watch, Notify};

    use super::*;
    use crate::p2p::{NetTotals, PeerKind, PeerRegistry};

    fn make_coinbase(height: i32, value: i64) -> Transaction {
        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x51 + (height as u8), 0x00],
                sequence: u32::MAX,
            }],
            vout: vec![TxOut {
                value,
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
        }
    }

    fn make_bg_config(
        primary_chainstate: Arc<ChainState<Store>>,
        primary_store: Arc<Store>,
        params: Arc<ChainParams>,
        flags: ValidationFlags,
        data_dir: PathBuf,
        shutdown_tx: watch::Sender<bool>,
        shutdown_rx: watch::Receiver<bool>,
        mismatch_detected: Arc<AtomicBool>,
    ) -> BackgroundVerifyConfig {
        BackgroundVerifyConfig {
            primary_chainstate,
            primary_store,
            write_lock: Arc::new(Mutex::new(())),
            params,
            flags,
            backend: Backend::Memory,
            data_dir,
            addr_book: Arc::new(AddrBook::default()),
            header_peer_book: Arc::new(HeaderPeerBook::default()),
            peer_ctx: PeerContext {
                net_totals: Arc::new(NetTotals::default()),
                registry: Arc::new(PeerRegistry::default()),
                kind: PeerKind::Block,
            },
            shutdown_tx,
            shutdown_rx,
            activate_notify: Arc::new(Notify::new()),
            mismatch_detected,
            max_stall_duration: None,
        }
    }

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "fluxd-assumeutxo-bg-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn assumeutxo_background_loop_triggers_fail_closed_shutdown_on_tampered_snapshot() {
        let dir = TempDirGuard::new("tamper");
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).expect("src dir");
        fs::create_dir_all(&dst_dir).expect("dst dir");

        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 100_000;

        let flags = ValidationFlags {
            check_pow: false,
            check_pon: false,
            check_script: true,
            check_shielded: false,
            assume_valid_checkpoints: false,
            shielded_params: None,
            metrics: None,
        };

        let src_store = Arc::new(Store::memory());
        let src_cs = ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&src_store),
            FlatFileStore::new(src_dir.join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new_with_prefix(src_dir.join("blocks"), "undo", 1024 * 1024)
                .expect("undo"),
            1024,
            ChainStateOptions::standard(),
        );

        let mut prev_hash = [0u8; 32];
        let mut prev_time = params.consensus.genesis_time;
        let mut raw_blocks: Vec<(Hash256, Vec<u8>)> = Vec::new();
        for height in 0..=2 {
            let cb = make_coinbase(height, block_subsidy(height, &params.consensus));
            let txid = cb.txid().expect("txid");
            let time = if height == 0 {
                prev_time
            } else {
                prev_time + 150
            };
            let bits = if height == 0 {
                0x200f_0f0f
            } else {
                src_cs
                    .next_work_required_bits(&prev_hash, height, time as i64, &params.consensus)
                    .expect("bits")
            };
            let block = Block {
                header: BlockHeader {
                    version: 4,
                    prev_block: prev_hash,
                    merkle_root: txid,
                    final_sapling_root: [0u8; 32],
                    time,
                    bits,
                    nonce: [0u8; 32],
                    solution: Vec::new(),
                    nodes_collateral: OutPoint::null(),
                    block_sig: Vec::new(),
                },
                transactions: vec![cb],
            };
            let hash = block.header.hash();
            if height == 0 {
                params.consensus.hash_genesis_block = hash;
            }
            let raw = block.consensus_encode().expect("encode block");
            let mut hdr_batch = WriteBatch::new();
            src_cs
                .insert_headers_batch_with_pow(
                    std::slice::from_ref(&block.header),
                    &params.consensus,
                    &mut hdr_batch,
                    false,
                )
                .expect("insert header");
            src_cs.commit_batch(hdr_batch).expect("commit header");
            let batch = src_cs
                .connect_block(
                    &block,
                    height,
                    &params,
                    &flags,
                    false,
                    None,
                    None,
                    Some(&raw),
                    None,
                )
                .expect("connect block");
            src_cs.commit_batch(batch).expect("commit block");
            raw_blocks.push((hash, raw));
            prev_hash = hash;
            prev_time = time;
        }

        // Inject a forged Sapling nullifier into the snapshot before exporting.
        let mut tamper = WriteBatch::new();
        tamper.put(Column::NullifierSapling, [0xaa; 32], []);
        src_cs.commit_batch(tamper).expect("inject tamper");

        let mut snap_bytes = Vec::new();
        let exported = src_cs
            .export_snapshot(Network::Regtest, &mut snap_bytes)
            .expect("export snapshot");
        let file_sha_hex = format_sha256_hex(&exported.file_sha256);

        let dst_store = Arc::new(Store::memory());
        let dst_cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&dst_store),
            FlatFileStore::new(dst_dir.join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new_with_prefix(dst_dir.join("blocks"), "undo", 1024 * 1024)
                .expect("undo"),
            1024,
            ChainStateOptions::standard(),
        ));
        activate_assumeutxo_snapshot(
            dst_cs.as_ref(),
            &params,
            Cursor::new(&snap_bytes),
            Some(&file_sha_hex),
            &[],
        )
        .expect("activate");

        // Stage local historical blocks in primary UnconnectedBlock so background replay runs
        // completely offline without needing P2P peers.
        let mut stage_batch = WriteBatch::new();
        for (hash, raw) in &raw_blocks {
            dst_cs.store_unconnected_block_bytes(&mut stage_batch, hash, raw);
        }
        dst_cs.commit_batch(stage_batch).expect("stage blocks");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mismatch_detected = Arc::new(AtomicBool::new(false));
        let cfg = make_bg_config(
            Arc::clone(&dst_cs),
            Arc::clone(&dst_store),
            Arc::new(params),
            flags,
            dst_dir,
            shutdown_tx,
            shutdown_rx.clone(),
            Arc::clone(&mismatch_detected),
        );

        assumeutxo_background_loop(cfg).await;

        assert!(
            mismatch_detected.load(Ordering::Acquire),
            "background mismatch must latch shared mismatch flag"
        );
        assert!(
            *shutdown_rx.borrow(),
            "background mismatch must trigger fail-closed node shutdown"
        );
        let reason = dst_cs
            .assumeutxo_mismatch_reason()
            .expect("read mismatch")
            .expect("mismatch reason present");
        assert!(
            reason.contains("state commitment mismatch"),
            "unexpected mismatch reason: {reason}"
        );
    }

    #[tokio::test]
    async fn assumeutxo_background_loop_triggers_fail_closed_shutdown_on_existing_mismatch() {
        let dir = TempDirGuard::new("existing-mismatch");
        let store = Arc::new(Store::memory());
        let cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            FlatFileStore::new(dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new_with_prefix(dir.path().join("blocks"), "undo", 1024 * 1024)
                .expect("undo"),
            1024,
            ChainStateOptions::standard(),
        ));
        cs.save_assumeutxo_state(&AssumeUtxoState {
            snapshot_height: 10,
            snapshot_block_hash: [0x11; 32],
            snapshot_file_sha256: [0x22; 32],
            snapshot_state_commitment: [0x33; 32],
            background_validated_height: 10,
            status: AssumeUtxoStatus::Mismatch("persisted tamper mismatch".to_string()),
            started_at_unix: 1_700_000_000,
            verified_at_unix: None,
        })
        .expect("save mismatch");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mismatch_detected = Arc::new(AtomicBool::new(false));
        let cfg = make_bg_config(
            cs,
            store,
            Arc::new(chain_params(Network::Regtest)),
            ValidationFlags::default(),
            dir.path().to_path_buf(),
            shutdown_tx,
            shutdown_rx.clone(),
            Arc::clone(&mismatch_detected),
        );

        assumeutxo_background_loop(cfg).await;

        assert!(mismatch_detected.load(Ordering::Acquire));
        assert!(*shutdown_rx.borrow());
    }

    #[tokio::test]
    async fn assumeutxo_background_loop_escalates_persistent_stall_to_fail_closed_mismatch() {
        let dir = TempDirGuard::new("stall-mismatch");
        let store = Arc::new(Store::memory());
        let cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            FlatFileStore::new(dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new_with_prefix(dir.path().join("blocks"), "undo", 1024 * 1024)
                .expect("undo"),
            1024,
            ChainStateOptions::standard(),
        ));
        // ActiveValidating snapshot at height 5 with NO HeightIndex entries at all -> unfetchable stall.
        cs.save_assumeutxo_state(&AssumeUtxoState {
            snapshot_height: 5,
            snapshot_block_hash: [0xaa; 32],
            snapshot_file_sha256: [0xbb; 32],
            snapshot_state_commitment: [0xcc; 32],
            background_validated_height: 0,
            status: AssumeUtxoStatus::ActiveValidating,
            started_at_unix: 1_700_000_000,
            verified_at_unix: None,
        })
        .expect("save validating state");

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mismatch_detected = Arc::new(AtomicBool::new(false));
        let mut cfg = make_bg_config(
            Arc::clone(&cs),
            Arc::clone(&store),
            Arc::new(chain_params(Network::Regtest)),
            ValidationFlags::default(),
            dir.path().to_path_buf(),
            shutdown_tx,
            shutdown_rx.clone(),
            Arc::clone(&mismatch_detected),
        );
        cfg.max_stall_duration = Some(Duration::from_millis(80));

        tokio::time::timeout(Duration::from_secs(5), assumeutxo_background_loop(cfg))
            .await
            .expect("stalled validation must fail closed promptly");

        assert!(mismatch_detected.load(Ordering::Acquire));
        assert!(*shutdown_rx.borrow());
        let persisted = cs
            .assumeutxo_state()
            .expect("read persisted state")
            .expect("state present");
        match persisted.status {
            AssumeUtxoStatus::Mismatch(reason) => {
                assert!(
                    reason.contains("stalled without progress"),
                    "unexpected mismatch reason: {reason}"
                );
            }
            other => panic!("expected persisted Mismatch on stall, got {other:?}"),
        }
    }
}
