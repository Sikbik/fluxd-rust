//! Low-priority background AssumeUTXO validation runner for the daemon.
//!
//! When an AssumeUTXO snapshot is active (`AssumeUtxoStatus::ActiveValidating`), this module
//! drives [`BackgroundChainValidator`] in an isolated shadow store under
//! `<data_dir>/assumeutxo-verify/`, feeding historical blocks `0..=snapshot_height` from local
//! flatfiles when available or verified archival P2P peers (`NODE_NETWORK`, honoring fail-closed
//! Tor/SOCKS5 routing via `connect_to_peers`). Progress is persisted periodically and on graceful
//! shutdown without blocking tip sync, RPC serving, or mempool relay.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    build_genesis_block, connect_to_peers_excluding, fetch_blocks_on_peer_inner, AddrBook, Backend,
    HeaderPeerBook, Peer, PeerContext, Store, DEFAULT_MAX_FLATFILE_SIZE,
};

pub const ASSUMEUTXO_VERIFY_DIR: &str = "assumeutxo-verify";

const BG_BLOCK_BATCH: usize = 32;
const BG_PERSIST_INTERVAL: u32 = 100;
const BG_PROGRESS_LOG_INTERVAL: i32 = 5_000;
const BG_YIELD_DELAY: Duration = Duration::from_millis(20);
const BG_RETRY_MIN: Duration = Duration::from_secs(2);
const BG_RETRY_MAX: Duration = Duration::from_secs(30);
/// Per-peer no-progress threshold before rotating away from a stalled archival peer.
const BG_PEER_STALL_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// Default interval between recoverable operator warnings when overall background progress stalls.
const BG_STALL_WARN_INTERVAL: Duration = Duration::from_secs(5 * 60);
const PEER_ROTATION_BASE_COOLDOWN: Duration = Duration::from_secs(60);
const PEER_ROTATION_MAX_COOLDOWN: Duration = Duration::from_secs(15 * 60);
const PEER_ROTATION_MAX_ENTRIES: usize = 256;
const MAX_CONSECUTIVE_FINALIZE_ERRORS_BEFORE_RESTART: u32 = 3;
const SHADOW_SNAPSHOT_MARKER: &str = "snapshot.meta";

/// Shared runtime health and persistent operator alert state for the AssumeUTXO background
/// validator. Ensures worker panics, non-transient finalization errors, and recoverable fetch
/// stalls are surfaced persistently rather than silently leaving the node stuck in
/// `ActiveValidating`.
#[derive(Default)]
pub(crate) struct AssumeUtxoBgHealth {
    last_alert: Mutex<Option<String>>,
    worker_panics: AtomicU64,
    finalization_errors: AtomicU64,
    peer_rotations: AtomicU64,
    stall_warnings: AtomicU64,
}

impl AssumeUtxoBgHealth {
    pub(crate) fn record_alert(&self, message: String) {
        if let Ok(mut guard) = self.last_alert.lock() {
            *guard = Some(message);
        }
    }

    pub(crate) fn clear_alert(&self) {
        if let Ok(mut guard) = self.last_alert.lock() {
            *guard = None;
        }
    }

    #[cfg(any(feature = "operator", test))]
    pub(crate) fn last_alert(&self) -> Option<String> {
        self.last_alert.lock().ok().and_then(|guard| guard.clone())
    }

    pub(crate) fn record_panic(&self, message: String) {
        self.worker_panics.fetch_add(1, Ordering::Relaxed);
        self.record_alert(message);
    }

    pub(crate) fn record_finalization_error(&self, message: String) {
        self.finalization_errors.fetch_add(1, Ordering::Relaxed);
        self.record_alert(message);
    }

    pub(crate) fn record_peer_rotation(&self) {
        self.peer_rotations.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_stall_warning(&self, message: String) {
        self.stall_warnings.fetch_add(1, Ordering::Relaxed);
        self.record_alert(message);
    }

    #[cfg(test)]
    pub(crate) fn worker_panics(&self) -> u64 {
        self.worker_panics.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn finalization_errors(&self) -> u64 {
        self.finalization_errors.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn peer_rotations(&self) -> u64 {
        self.peer_rotations.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn stall_warnings(&self) -> u64 {
        self.stall_warnings.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Debug)]
struct DeprioritizedPeer {
    strikes: u32,
    cooldown_until: Instant,
}

/// Tracks failing, stalled, or non-committed-signature-serving archival peers so the background
/// validator deprioritizes them and rotates to healthy peers instead of stalling on one peer.
#[derive(Debug)]
struct PeerRotationTracker {
    penalties: HashMap<String, DeprioritizedPeer>,
    base_cooldown: Duration,
    max_cooldown: Duration,
    max_entries: usize,
    rotations: u64,
}

impl PeerRotationTracker {
    fn new(base_cooldown: Duration, max_cooldown: Duration, max_entries: usize) -> Self {
        Self {
            penalties: HashMap::new(),
            base_cooldown,
            max_cooldown,
            max_entries: max_entries.max(1),
            rotations: 0,
        }
    }

    fn penalize(&mut self, peer_key: &str, now: Instant) -> Duration {
        self.rotations = self.rotations.saturating_add(1);
        let strikes = self
            .penalties
            .get(peer_key)
            .map(|entry| entry.strikes.saturating_add(1).min(10))
            .unwrap_or(1);
        let multiplier = 1u32
            .checked_shl(strikes.saturating_sub(1))
            .unwrap_or(u32::MAX);
        let cooldown = self
            .base_cooldown
            .saturating_mul(multiplier)
            .min(self.max_cooldown);

        if !self.penalties.contains_key(peer_key) && self.penalties.len() >= self.max_entries {
            self.penalties.retain(|_, entry| entry.cooldown_until > now);
            while self.penalties.len() >= self.max_entries {
                let Some(oldest_key) = self
                    .penalties
                    .iter()
                    .min_by_key(|(_, entry)| entry.cooldown_until)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.penalties.remove(&oldest_key);
            }
        }

        self.penalties.insert(
            peer_key.to_string(),
            DeprioritizedPeer {
                strikes,
                cooldown_until: now + cooldown,
            },
        );
        cooldown
    }

    fn record_progress(&mut self, peer_key: &str) {
        self.penalties.remove(peer_key);
    }

    fn active_exclusions(&mut self, now: Instant) -> HashSet<String> {
        self.penalties.retain(|_, entry| entry.cooldown_until > now);
        self.penalties.keys().cloned().collect()
    }

    fn rotations(&self) -> u64 {
        self.rotations
    }

    #[cfg(test)]
    fn strikes(&self, peer_key: &str) -> u32 {
        self.penalties.get(peer_key).map_or(0, |e| e.strikes)
    }
}

impl Default for PeerRotationTracker {
    fn default() -> Self {
        Self::new(
            PEER_ROTATION_BASE_COOLDOWN,
            PEER_ROTATION_MAX_COOLDOWN,
            PEER_ROTATION_MAX_ENTRIES,
        )
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TestFaultKind {
    BatchPanic,
    FinalizeError,
    FinalizePanic,
}

#[cfg(test)]
pub(crate) struct TestFaultHook {
    fault: TestFaultKind,
    remaining: AtomicU64,
}

#[cfg(test)]
impl TestFaultHook {
    pub(crate) fn once(fault: TestFaultKind) -> Arc<Self> {
        Arc::new(Self {
            fault,
            remaining: AtomicU64::new(1),
        })
    }

    fn take(&self, wanted: TestFaultKind) -> bool {
        if self.fault != wanted {
            return false;
        }
        let mut current = self.remaining.load(Ordering::SeqCst);
        while let Some(next) = current.checked_sub(1) {
            match self
                .remaining
                .compare_exchange(current, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
        false
    }
}

enum SessionOutcome {
    /// Background validation reached `Verified`, confirmed a genuine `Mismatch`, or received shutdown.
    Finished,
    /// Worker panicked or encountered a persistent error requiring a clean session restart after backoff.
    RestartRequired { reason: String },
}

pub(crate) struct BackgroundVerifyConfig {
    pub primary_chainstate: Arc<ChainState<Store>>,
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
    pub health: Arc<AssumeUtxoBgHealth>,
    /// Optional override for the recoverable stall warning & per-peer rotation cadence (for tests).
    pub stall_warn_interval: Option<Duration>,
    #[cfg(test)]
    pub test_fault_hook: Option<Arc<TestFaultHook>>,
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
    shutdown: watch::Sender<bool>,
) -> Result<Arc<ChainState<Store>>, String> {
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

    let shadow = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
        Arc::clone(&shadow_store),
        blocks.with_durability(Arc::clone(shadow_store.durability())),
        undo.with_durability(Arc::clone(shadow_store.durability())),
        50_000,
        ChainStateOptions::lite(),
    ));
    crate::configure_durability(&shadow, shutdown);
    if matches!(backend, Backend::Fjall) {
        shadow
            .recover_flatfiles_on_startup()
            .map_err(|e| format!("AssumeUTXO shadow flatfile recovery failed: {e}"))?;
    }
    Ok(shadow)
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
    let min_retry = cfg
        .stall_warn_interval
        .map(|d| BG_RETRY_MIN.min(d.max(Duration::from_millis(20))))
        .unwrap_or(BG_RETRY_MIN);
    let max_retry = cfg
        .stall_warn_interval
        .map(|d| BG_RETRY_MAX.min(d.saturating_mul(2).max(Duration::from_millis(50))))
        .unwrap_or(BG_RETRY_MAX);
    let mut state_retry_delay = min_retry;
    let mut session_retry_delay = min_retry;

    loop {
        if *cfg.shutdown_rx.borrow() {
            return;
        }

        match cfg.primary_chainstate.assumeutxo_state() {
            Ok(Some(state)) => {
                state_retry_delay = min_retry;
                if state.status.is_verified() {
                    cfg.health.clear_alert();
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
                match run_validation_session(&mut cfg, state, &verify_root).await {
                    SessionOutcome::Finished => return,
                    SessionOutcome::RestartRequired { reason } => {
                        let alert = format!(
                            "AssumeUTXO background validator hit recoverable session failure and will retry in {}s: {reason}",
                            session_retry_delay.as_secs()
                        );
                        log_error!("!!! OPERATOR ALERT: {alert} !!!");
                        cfg.health.record_alert(alert);
                        if wait_or_shutdown(session_retry_delay, &mut cfg.shutdown_rx).await {
                            return;
                        }
                        session_retry_delay = session_retry_delay.saturating_mul(2).min(max_retry);
                    }
                }
            }
            Ok(None) => {
                state_retry_delay = min_retry;
                session_retry_delay = min_retry;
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
                let alert = format!(
                    "AssumeUTXO background validator hit transient error reading state (retrying in {}s): {err}",
                    state_retry_delay.as_secs()
                );
                log_warn!("{alert}");
                cfg.health.record_alert(alert);
                if wait_or_shutdown(state_retry_delay, &mut cfg.shutdown_rx).await {
                    return;
                }
                state_retry_delay = state_retry_delay.saturating_mul(2).min(max_retry);
            }
            Err(err) => {
                let alert = format!(
                    "AssumeUTXO background validator failed to read persisted state (retrying in {}s): {err}",
                    state_retry_delay.as_secs()
                );
                log_error!("!!! OPERATOR ALERT: {alert} !!!");
                cfg.health.record_alert(alert);
                if wait_or_shutdown(state_retry_delay, &mut cfg.shutdown_rx).await {
                    return;
                }
                state_retry_delay = state_retry_delay.saturating_mul(2).min(max_retry);
            }
        }
    }
}

fn penalize_and_rotate_peer(
    cfg: &BackgroundVerifyConfig,
    peer_opt: &mut Option<Peer>,
    peer_rotation: &mut PeerRotationTracker,
    peer_stall_since: &mut Instant,
    reason: &str,
) {
    if let Some(peer) = peer_opt.take() {
        let addr = peer.addr();
        let display = peer.display_addr();
        cfg.header_peer_book.record_failure(addr);
        if crate::p2p::is_globally_routable_ip(addr.ip()) {
            cfg.addr_book.record_failure(addr);
        }
        let cooldown = peer_rotation.penalize(&display, Instant::now());
        cfg.health.record_peer_rotation();
        log_warn!(
            "AssumeUTXO deprioritizing peer {} for {}s and rotating to another archival peer: {}",
            display,
            cooldown.as_secs(),
            reason
        );
    }
    // Always reset the per-peer stall timer on rotation so the next peer starts fresh.
    *peer_stall_since = Instant::now();
}

fn surface_recoverable_stall(
    cfg: &BackgroundVerifyConfig,
    overall_last_progress: Instant,
    last_stall_warn: &mut Option<Instant>,
    stall_warn_interval: Duration,
    current_height: i32,
    target_height: i32,
    rotations: u64,
    reason: &str,
) {
    let elapsed = overall_last_progress.elapsed();
    let should_warn = elapsed >= stall_warn_interval
        && last_stall_warn.is_none_or(|ts| ts.elapsed() >= stall_warn_interval);
    if should_warn {
        let alert = format!(
            "AssumeUTXO background validation has not advanced from height {current_height}/{target_height} for {}s ({reason}; rotated {rotations} peer(s)). \
             This is recoverable; continuing to rotate archival peers without marking snapshot mismatch.",
            elapsed.as_secs()
        );
        log_warn!("{alert}");
        cfg.health.record_stall_warning(alert);
        *last_stall_warn = Some(Instant::now());
    }
}

async fn run_validation_session(
    cfg: &mut BackgroundVerifyConfig,
    initial_state: AssumeUtxoState,
    verify_root: &std::path::Path,
) -> SessionOutcome {
    let stall_warn_interval = cfg.stall_warn_interval.unwrap_or(BG_STALL_WARN_INTERVAL);
    let peer_stall_timeout = cfg
        .stall_warn_interval
        .unwrap_or(BG_PEER_STALL_TIMEOUT)
        .min(BG_PEER_STALL_TIMEOUT);
    let min_retry = BG_RETRY_MIN.min(stall_warn_interval.max(Duration::from_millis(20)));
    let max_retry = BG_RETRY_MAX.min(
        stall_warn_interval
            .saturating_mul(2)
            .max(Duration::from_millis(50)),
    );

    let mut init_retry_delay = min_retry;
    let shadow = loop {
        if *cfg.shutdown_rx.borrow() {
            return SessionOutcome::Finished;
        }
        match open_shadow_chainstate(
            cfg.backend,
            verify_root,
            &initial_state,
            cfg.shutdown_tx.clone(),
        ) {
            Ok(shadow) => break shadow,
            Err(err) => {
                let alert = format!(
                    "AssumeUTXO background validator could not initialize shadow store (retrying in {}s): {err}",
                    init_retry_delay.as_secs()
                );
                log_warn!("{alert}");
                cfg.health.record_alert(alert);
                if wait_or_shutdown(init_retry_delay, &mut cfg.shutdown_rx).await {
                    return SessionOutcome::Finished;
                }
                init_retry_delay = init_retry_delay.saturating_mul(2).min(max_retry);
            }
        }
    };

    let validator = match BackgroundChainValidator::new(
        Arc::clone(&cfg.primary_chainstate),
        shadow,
        cfg.params.as_ref().clone(),
        cfg.flags.clone(),
        initial_state.clone(),
    ) {
        Ok(v) => v
            .with_write_lock(Arc::clone(&cfg.write_lock))
            .with_persist_interval(BG_PERSIST_INTERVAL),
        Err(AssumeUtxoError::AlreadyFinished(status)) => {
            if status.is_verified() {
                cfg.health.clear_alert();
                if verify_root.exists() {
                    let _ = fs::remove_dir_all(verify_root);
                }
                return SessionOutcome::Finished;
            }
            if let Some(reason) = status.mismatch_reason() {
                trigger_mismatch_fail_closed(cfg, initial_state.snapshot_height, reason);
                return SessionOutcome::Finished;
            }
            return SessionOutcome::RestartRequired {
                reason: format!("unexpected finished validator state: {}", status.as_str()),
            };
        }
        Err(err) => {
            return SessionOutcome::RestartRequired {
                reason: format!("AssumeUTXO background validator failed to start: {err}"),
            };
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
    let mut peer_rotation = PeerRotationTracker::default();
    let mut retry_delay = min_retry;
    let mut last_logged_height: i32 = resume_height.saturating_sub(1);
    let mut overall_last_progress = Instant::now();
    let mut peer_stall_since = Instant::now();
    let mut last_stall_warn: Option<Instant> = None;
    let mut consecutive_finalize_errors: u32 = 0;

    loop {
        if *cfg.shutdown_rx.borrow() {
            if let Some(mut v) = validator_opt.take() {
                if let Err(err) = v.flush_progress() {
                    log_warn!("AssumeUTXO failed to flush progress on shutdown: {err}");
                }
            }
            return SessionOutcome::Finished;
        }

        let plan_result = {
            let v = validator_opt.as_ref().expect("validator active");
            let target_h = v.state().snapshot_height;
            let validated_h = v.state().background_validated_height;
            match v.next_height() {
                Err(err) => Err((
                    validated_h,
                    target_h,
                    format!("failed to read shadow tip: {err}"),
                )),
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
                                log_warn!(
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
                        Some(reason) => Err((next_h, target_h, reason)),
                        None => Ok((next_h, target_h, hashes)),
                    }
                }
            }
        };
        let (next_height, target_height, planned_hashes) = match plan_result {
            Ok(tuple) => tuple,
            Err((cur_h, target_h, reason)) => {
                surface_recoverable_stall(
                    cfg,
                    overall_last_progress,
                    &mut last_stall_warn,
                    stall_warn_interval,
                    cur_h,
                    target_h,
                    peer_rotation.rotations(),
                    &reason,
                );
                if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                    break;
                }
                retry_delay = retry_delay.saturating_mul(2).min(max_retry);
                continue;
            }
        };

        if planned_hashes.is_empty() && next_height > target_height {
            let mut v = validator_opt.take().expect("validator active");
            #[cfg(test)]
            let fault_hook = cfg.test_fault_hook.clone();
            let join_res = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(hook) = fault_hook.as_ref() {
                    if hook.take(TestFaultKind::FinalizePanic) {
                        panic!("injected test panic during AssumeUTXO finalization");
                    }
                    if hook.take(TestFaultKind::FinalizeError) {
                        return (
                            v,
                            Err(AssumeUtxoError::InvalidState(
                                "injected non-transient finalization error".to_string(),
                            )),
                        );
                    }
                }
                let res = v.finalize_if_complete();
                (v, res)
            })
            .await;
            match join_res {
                Ok((v, Ok(Some(BackgroundStepOutcome::Verified { .. })))) => {
                    drop(v);
                    cfg.health.clear_alert();
                    if verify_root.exists() {
                        let _ = fs::remove_dir_all(verify_root);
                    }
                    return SessionOutcome::Finished;
                }
                Ok((v, Ok(Some(BackgroundStepOutcome::Mismatch(reason))))) => {
                    let snapshot_height = v.state().snapshot_height;
                    drop(v);
                    trigger_mismatch_fail_closed(cfg, snapshot_height, &reason);
                    return SessionOutcome::Finished;
                }
                Ok((v, Ok(Some(BackgroundStepOutcome::Validated { .. })))) | Ok((v, Ok(None))) => {
                    consecutive_finalize_errors = 0;
                    validator_opt = Some(v);
                    continue;
                }
                Ok((v, Err(AssumeUtxoError::AlreadyFinished(status)))) => {
                    let snapshot_height = v.state().snapshot_height;
                    drop(v);
                    if status.is_verified() {
                        cfg.health.clear_alert();
                        if verify_root.exists() {
                            let _ = fs::remove_dir_all(verify_root);
                        }
                        return SessionOutcome::Finished;
                    }
                    if let Some(reason) = status.mismatch_reason() {
                        trigger_mismatch_fail_closed(cfg, snapshot_height, reason);
                        return SessionOutcome::Finished;
                    }
                    return SessionOutcome::RestartRequired {
                        reason: format!(
                            "AssumeUTXO finalization saw unexpected status {}",
                            status.as_str()
                        ),
                    };
                }
                Ok((v, Err(err))) if err.is_transient() => {
                    let alert = format!(
                        "AssumeUTXO finalization hit transient storage/I/O error (retrying in {}s): {err}",
                        retry_delay.as_secs()
                    );
                    log_warn!("{alert}");
                    cfg.health.record_alert(alert);
                    validator_opt = Some(v);
                    if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                        break;
                    }
                    retry_delay = retry_delay.saturating_mul(2).min(max_retry);
                    continue;
                }
                Ok((v, Err(err))) => {
                    consecutive_finalize_errors = consecutive_finalize_errors.saturating_add(1);
                    let alert = format!(
                        "AssumeUTXO finalization error (attempt {consecutive_finalize_errors}, retrying in {}s): {err}",
                        retry_delay.as_secs()
                    );
                    log_error!("!!! OPERATOR ALERT: {alert} !!!");
                    cfg.health.record_finalization_error(alert.clone());
                    if consecutive_finalize_errors >= MAX_CONSECUTIVE_FINALIZE_ERRORS_BEFORE_RESTART
                    {
                        drop(v);
                        return SessionOutcome::RestartRequired { reason: alert };
                    }
                    validator_opt = Some(v);
                    if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                        break;
                    }
                    retry_delay = retry_delay.saturating_mul(2).min(max_retry);
                    continue;
                }
                Err(err) => {
                    let alert = format!("AssumeUTXO finalization worker panicked: {err}");
                    log_error!("!!! OPERATOR ALERT: {alert} !!!");
                    cfg.health.record_panic(alert.clone());
                    return SessionOutcome::RestartRequired { reason: alert };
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
            if peer_opt.is_some() && peer_stall_since.elapsed() >= peer_stall_timeout {
                let stalled_secs = peer_stall_since.elapsed().as_secs();
                penalize_and_rotate_peer(
                    cfg,
                    &mut peer_opt,
                    &mut peer_rotation,
                    &mut peer_stall_since,
                    &format!("peer made no progress for {stalled_secs}s at height {next_height}"),
                );
            }

            if peer_opt.is_none() {
                let exclusions = peer_rotation.active_exclusions(Instant::now());
                match connect_to_peers_excluding(
                    cfg.params.as_ref(),
                    1,
                    next_height,
                    target_height.max(next_height.saturating_add(500)),
                    Some(cfg.addr_book.as_ref()),
                    &cfg.peer_ctx,
                    Some(cfg.header_peer_book.as_ref()),
                    &exclusions,
                )
                .await
                {
                    Ok(mut peers) if !peers.is_empty() => {
                        peer_opt = Some(peers.remove(0));
                        peer_stall_since = Instant::now();
                        retry_delay = min_retry;
                    }
                    Ok(_) => {
                        surface_recoverable_stall(
                            cfg,
                            overall_last_progress,
                            &mut last_stall_warn,
                            stall_warn_interval,
                            next_height,
                            target_height,
                            peer_rotation.rotations(),
                            "no reachable archival peers",
                        );
                        if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                            break;
                        }
                        retry_delay = retry_delay.saturating_mul(2).min(max_retry);
                        continue;
                    }
                    Err(err) => {
                        log_warn!("AssumeUTXO background peer connect retrying: {err}");
                        surface_recoverable_stall(
                            cfg,
                            overall_last_progress,
                            &mut last_stall_warn,
                            stall_warn_interval,
                            next_height,
                            target_height,
                            peer_rotation.rotations(),
                            &format!("peer connect failed: {err}"),
                        );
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
                    retry_delay = min_retry;
                }
                Err(err) => {
                    let stall_reason = format!(
                        "archival peer could not serve snapshot ancestor block {next_height}: {err}"
                    );
                    penalize_and_rotate_peer(
                        cfg,
                        &mut peer_opt,
                        &mut peer_rotation,
                        &mut peer_stall_since,
                        &stall_reason,
                    );
                    surface_recoverable_stall(
                        cfg,
                        overall_last_progress,
                        &mut last_stall_warn,
                        stall_warn_interval,
                        next_height,
                        target_height,
                        peer_rotation.rotations(),
                        &stall_reason,
                    );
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
            let stall_reason = format!(
                "archival peer did not return snapshot ancestor block at height {next_height}"
            );
            penalize_and_rotate_peer(
                cfg,
                &mut peer_opt,
                &mut peer_rotation,
                &mut peer_stall_since,
                &stall_reason,
            );
            surface_recoverable_stall(
                cfg,
                overall_last_progress,
                &mut last_stall_warn,
                stall_warn_interval,
                next_height,
                target_height,
                peer_rotation.rotations(),
                &stall_reason,
            );
            if wait_or_shutdown(retry_delay, &mut cfg.shutdown_rx).await {
                break;
            }
            retry_delay = retry_delay.saturating_mul(2).min(max_retry);
            continue;
        }

        // Run CPU-intensive consensus validation on a blocking thread so async tip sync & RPC stay
        // responsive.
        let mut v = validator_opt.take().expect("validator active");
        #[cfg(test)]
        let fault_hook = cfg.test_fault_hook.clone();
        let join_res = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(hook) = fault_hook.as_ref() {
                if hook.take(TestFaultKind::BatchPanic) {
                    panic!("injected test panic during AssumeUTXO block batch validation");
                }
            }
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
                let alert = format!("AssumeUTXO background validation worker panicked: {err}");
                log_error!("!!! OPERATOR ALERT: {alert} !!!");
                cfg.health.record_panic(alert.clone());
                return SessionOutcome::RestartRequired { reason: alert };
            }
        };

        if let Some(outcome) = last_outcome {
            match outcome {
                BackgroundStepOutcome::Verified { .. } => {
                    drop(v);
                    cfg.health.clear_alert();
                    if verify_root.exists() {
                        if let Err(err) = fs::remove_dir_all(verify_root) {
                            log_warn!(
                                "AssumeUTXO verified cleanly, but failed to clean up {}: {err}",
                                verify_root.display()
                            );
                        }
                    }
                    return SessionOutcome::Finished;
                }
                BackgroundStepOutcome::Mismatch(reason) => {
                    let snapshot_height = v.state().snapshot_height;
                    drop(v);
                    trigger_mismatch_fail_closed(cfg, snapshot_height, &reason);
                    return SessionOutcome::Finished;
                }
                BackgroundStepOutcome::Validated {
                    height,
                    target_height,
                } => {
                    retry_delay = min_retry;
                    overall_last_progress = Instant::now();
                    peer_stall_since = Instant::now();
                    last_stall_warn = None;
                    consecutive_finalize_errors = 0;
                    cfg.health.clear_alert();
                    if let Some(peer) = peer_opt.as_ref() {
                        peer_rotation.record_progress(&peer.display_addr());
                        if crate::p2p::is_globally_routable_ip(peer.addr().ip()) {
                            cfg.header_peer_book.record_success(peer.addr());
                        }
                    }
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
                let alert = format!(
                    "AssumeUTXO background validation hit transient storage/I/O error (retrying in {}s): {err}",
                    retry_delay.as_secs()
                );
                log_warn!("{alert}");
                cfg.health.record_alert(alert);
                // Transient storage or disk-full errors must never trigger a false permanent
                // `Mismatch`; reset the stall clock and continue retrying cleanly.
                overall_last_progress = Instant::now();
                peer_stall_since = Instant::now();
            } else {
                // Non-committed signature failure, bad encoding, or mismatched block from peer:
                // penalize and rotate away from this peer without marking durable `Mismatch`.
                let stall_reason = format!("peer served rejected block batch: {err}");
                penalize_and_rotate_peer(
                    cfg,
                    &mut peer_opt,
                    &mut peer_rotation,
                    &mut peer_stall_since,
                    &stall_reason,
                );
                surface_recoverable_stall(
                    cfg,
                    overall_last_progress,
                    &mut last_stall_warn,
                    stall_warn_interval,
                    next_height,
                    target_height,
                    peer_rotation.rotations(),
                    &stall_reason,
                );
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
    SessionOutcome::Finished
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
    use fluxd_consensus::constants::MIN_PON_BLOCK_VERSION;
    use fluxd_consensus::params::{chain_params, hash256_from_hex, Network};
    use fluxd_consensus::rewards::block_subsidy;
    use fluxd_consensus::upgrades::UpgradeIndex;
    use fluxd_primitives::address_to_script_pubkey;
    use fluxd_primitives::block::{Block, BlockHeader};
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
    use fluxd_storage::{Column, WriteBatch};
    use primitive_types::U256;
    use tokio::sync::{watch, Notify};

    use super::*;
    use crate::p2p::{NetTotals, PeerKind, PeerRegistry};

    fn make_coinbase(height: i32, params: &ChainParams) -> Transaction {
        let subsidy = block_subsidy(height, &params.consensus);
        let vout = if height >= 1 {
            // When PoN is active with zero confirmed FluxNodes, the full unclaimed node subsidy
            // remainder must be paid to the dev fund address alongside the minimum dev payout.
            let dev_script =
                address_to_script_pubkey(params.funding.dev_fund_address, params.network)
                    .expect("dev script");
            vec![TxOut {
                value: subsidy,
                script_pubkey: dev_script,
            }]
        } else {
            vec![TxOut {
                value: subsidy,
                script_pubkey: vec![0x51],
            }]
        };
        Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
            vin: vec![TxIn {
                prevout: OutPoint::null(),
                script_sig: vec![0x51 + (height as u8), 0x00],
                sequence: u32::MAX,
            }],
            vout,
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

    fn build_trustless_regtest_chain(
        src_dir: &std::path::Path,
        tip_height: i32,
    ) -> (
        ChainState<Store>,
        ChainParams,
        ValidationFlags,
        Vec<(Hash256, Vec<u8>)>,
    ) {
        let mut params = chain_params(Network::Regtest);
        params.consensus.checkpoints.clear();
        for upgrade in &mut params.consensus.upgrades {
            upgrade.activation_height = 100_000;
        }
        // Activate PoN at height 1 so heights 1..=tip_height pass full trustless validation
        // (`check_pow = true`, `check_pon = true`, `check_script = true`, `check_shielded = true`)
        // using the standard Regtest PoN collateral bypass.
        params.consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height = 1;

        let flags = ValidationFlags {
            check_pow: true,
            check_pon: true,
            check_script: true,
            check_shielded: true,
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

        let regtest_pon_collateral = OutPoint {
            hash: hash256_from_hex(
                "0x544553544e4f4400000000000000000000000000000000000000000000000000",
            )
            .expect("regtest pon collateral hash"),
            index: 0,
        };
        let genesis_bits = 0x200f_0f0fu32;
        let genesis_target =
            fluxd_pow::difficulty::compact_to_u256(genesis_bits).expect("genesis target");

        let mut prev_hash = [0u8; 32];
        let mut prev_time = params.consensus.genesis_time;
        let mut raw_blocks: Vec<(Hash256, Vec<u8>)> = Vec::new();
        for height in 0..=tip_height {
            let cb = make_coinbase(height, &params);
            let txid = cb.txid().expect("txid");
            let time = if height == 0 {
                prev_time
            } else {
                prev_time + 30
            };
            let bits = if height == 0 {
                genesis_bits
            } else {
                src_cs
                    .next_work_required_bits(&prev_hash, height, time as i64, &params.consensus)
                    .expect("bits")
            };
            let mut header = if height == 0 {
                BlockHeader {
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
                }
            } else {
                BlockHeader {
                    version: MIN_PON_BLOCK_VERSION,
                    prev_block: prev_hash,
                    merkle_root: txid,
                    final_sapling_root: [0u8; 32],
                    time,
                    bits,
                    nonce: [0u8; 32],
                    solution: Vec::new(),
                    nodes_collateral: regtest_pon_collateral.clone(),
                    block_sig: Vec::new(),
                }
            };
            if height == 0 {
                for nonce in 0u64..100_000 {
                    header.nonce[..8].copy_from_slice(&nonce.to_le_bytes());
                    if U256::from_little_endian(&header.hash()) <= genesis_target {
                        break;
                    }
                }
                assert!(U256::from_little_endian(&header.hash()) <= genesis_target);
            }
            let block = Block {
                header,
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
                    true,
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

        (src_cs, params, flags, raw_blocks)
    }

    #[cfg(unix)]
    #[test]
    fn shadow_directory_sync_failure_halts_future_publication() {
        use fluxd_chainstate::assumeutxo::{AssumeUtxoStatus, CommitmentVersion};
        use fluxd_storage::KeyValueStore;
        let dir = TempDirGuard::new("shadow-fsync");
        let (_primary, params, flags, raw) = build_trustless_regtest_chain(dir.path(), 0);
        let state = AssumeUtxoState {
            commitment_version: CommitmentVersion::V4,
            snapshot_height: 0,
            snapshot_block_hash: raw[0].0,
            snapshot_file_sha256: [0; 32],
            snapshot_state_commitment: [0; 32],
            background_validated_height: -1,
            status: AssumeUtxoStatus::ActiveValidating,
            started_at_unix: 1,
            verified_at_unix: None,
        };
        let (shutdown, stopped) = watch::channel(false);
        let root = dir.path().join("shadow");
        let shadow = open_shadow_chainstate(Backend::Fjall, &root, &state, shutdown).unwrap();
        shadow.try_set_flatfile_sync_on_append(false).unwrap();
        let block = Block::consensus_decode(&raw[0].1).unwrap();
        let mut headers = WriteBatch::new();
        shadow
            .insert_headers_batch_with_pow(
                std::slice::from_ref(&block.header),
                &params.consensus,
                &mut headers,
                true,
            )
            .unwrap();
        shadow.commit_batch(headers).unwrap();
        let batch = shadow
            .connect_block(
                &block,
                0,
                &params,
                &flags,
                false,
                None,
                None,
                Some(&raw[0].1),
                None,
            )
            .unwrap();
        // The buffered file remains open but syncing its directory now fails.
        fs::rename(root.join("blocks"), root.join("offline")).unwrap();
        let err = shadow.commit_batch(batch).unwrap_err();
        assert!(
            matches!(err, fluxd_chainstate::state::ChainStateError::Store(_)),
            "{err}"
        );
        assert!(*stopped.borrow());
        fs::rename(root.join("offline"), root.join("blocks")).unwrap();
        assert!(shadow.store().put(Column::Meta, b"next", b"write").is_err());
        drop(shadow);
        let (shutdown, _stopped) = watch::channel(false);
        let recovered = open_shadow_chainstate(Backend::Fjall, &root, &state, shutdown).unwrap();
        assert!(recovered.best_block().unwrap().is_none());
        assert!(recovered
            .store()
            .get(Column::Meta, b"next")
            .unwrap()
            .is_none());
    }

    fn make_bg_config(
        primary_chainstate: Arc<ChainState<Store>>,
        params: Arc<ChainParams>,
        flags: ValidationFlags,
        data_dir: PathBuf,
        shutdown_tx: watch::Sender<bool>,
        shutdown_rx: watch::Receiver<bool>,
        mismatch_detected: Arc<AtomicBool>,
        health: Arc<AssumeUtxoBgHealth>,
    ) -> BackgroundVerifyConfig {
        BackgroundVerifyConfig {
            primary_chainstate,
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
                manual_loopback: Arc::from([]),
                kind: PeerKind::Block,
            },
            shutdown_tx,
            shutdown_rx,
            activate_notify: Arc::new(Notify::new()),
            mismatch_detected,
            health,
            stall_warn_interval: None,
            test_fault_hook: None,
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

        let (src_cs, params, flags, raw_blocks) = build_trustless_regtest_chain(&src_dir, 2);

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
        let health = Arc::new(AssumeUtxoBgHealth::default());
        let cfg = make_bg_config(
            Arc::clone(&dst_cs),
            Arc::new(params),
            flags,
            dst_dir,
            shutdown_tx,
            shutdown_rx.clone(),
            Arc::clone(&mismatch_detected),
            health,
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
            commitment_version: fluxd_chainstate::assumeutxo::CommitmentVersion::V4,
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
        let health = Arc::new(AssumeUtxoBgHealth::default());
        let cfg = make_bg_config(
            cs,
            Arc::new(chain_params(Network::Regtest)),
            ValidationFlags::default(),
            dir.path().to_path_buf(),
            shutdown_tx,
            shutdown_rx.clone(),
            Arc::clone(&mismatch_detected),
            health,
        );

        assumeutxo_background_loop(cfg).await;

        assert!(mismatch_detected.load(Ordering::Acquire));
        assert!(*shutdown_rx.borrow());
    }

    #[tokio::test]
    async fn assumeutxo_background_stall_warns_without_marking_durable_mismatch() {
        let dir = TempDirGuard::new("recoverable-stall");
        let store = Arc::new(Store::memory());
        let cs = Arc::new(ChainState::new_with_utxo_cache_capacity_and_options(
            Arc::clone(&store),
            FlatFileStore::new(dir.path().join("blocks"), 1024 * 1024).expect("blocks"),
            FlatFileStore::new_with_prefix(dir.path().join("blocks"), "undo", 1024 * 1024)
                .expect("undo"),
            1024,
            ChainStateOptions::standard(),
        ));
        // ActiveValidating snapshot at height 5 with missing historical blocks/index -> pure stall.
        cs.save_assumeutxo_state(&AssumeUtxoState {
            commitment_version: fluxd_chainstate::assumeutxo::CommitmentVersion::V4,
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
        let health = Arc::new(AssumeUtxoBgHealth::default());
        let mut cfg = make_bg_config(
            Arc::clone(&cs),
            Arc::new(chain_params(Network::Regtest)),
            ValidationFlags::default(),
            dir.path().to_path_buf(),
            shutdown_tx.clone(),
            shutdown_rx.clone(),
            Arc::clone(&mismatch_detected),
            Arc::clone(&health),
        );
        cfg.stall_warn_interval = Some(Duration::from_millis(40));

        let handle = tokio::spawn(assumeutxo_background_loop(cfg));
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Pure fetch/missing-block stall must surface a recoverable warning without ever
        // marking durable `Mismatch` or triggering fail-closed shutdown.
        assert!(
            !mismatch_detected.load(Ordering::Acquire),
            "pure stall must NEVER set mismatch_detected"
        );
        assert!(
            !*shutdown_rx.borrow(),
            "pure stall must NEVER trigger fail-closed shutdown"
        );
        assert!(
            health.stall_warnings() >= 1,
            "expected at least one recoverable stall warning"
        );
        assert!(
            health
                .last_alert()
                .as_deref()
                .is_some_and(|msg| msg.contains("recoverable")),
            "expected recoverable stall alert, got {:?}",
            health.last_alert()
        );
        let persisted = cs
            .assumeutxo_state()
            .expect("read persisted state")
            .expect("state present");
        assert_eq!(
            persisted.status,
            AssumeUtxoStatus::ActiveValidating,
            "pure stall must remain ActiveValidating, never Mismatch"
        );

        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("shutdown promptly")
            .expect("loop join");
    }

    #[test]
    fn peer_rotation_tracker_deprioritizes_failing_peers_and_recovers_on_progress() {
        let base = Instant::now();
        let mut tracker =
            PeerRotationTracker::new(Duration::from_secs(30), Duration::from_secs(120), 2);

        // Penalizing peer A excludes it for 30s and counts a rotation.
        let cd1 = tracker.penalize("198.51.100.1:16125", base);
        assert_eq!(cd1, Duration::from_secs(30));
        assert_eq!(tracker.strikes("198.51.100.1:16125"), 1);
        assert_eq!(tracker.rotations(), 1);
        let excl = tracker.active_exclusions(base + Duration::from_secs(10));
        assert!(excl.contains("198.51.100.1:16125"));
        assert!(!excl.contains("198.51.100.2:16125"));

        // Second strike doubles cooldown to 60s; third caps at 120s.
        let cd2 = tracker.penalize("198.51.100.1:16125", base + Duration::from_secs(15));
        assert_eq!(cd2, Duration::from_secs(60));
        assert_eq!(tracker.strikes("198.51.100.1:16125"), 2);
        let cd3 = tracker.penalize("198.51.100.1:16125", base + Duration::from_secs(20));
        assert_eq!(cd3, Duration::from_secs(120));

        // Max entries bound evicts oldest cooldown cleanly when inserting a 3rd peer.
        let _ = tracker.penalize("198.51.100.2:16125", base + Duration::from_secs(25));
        let _ = tracker.penalize("198.51.100.3:16125", base + Duration::from_secs(30));
        let excl2 = tracker.active_exclusions(base + Duration::from_secs(31));
        assert!(excl2.len() <= 2);

        // Progress clears the peer's penalty immediately.
        tracker.record_progress("198.51.100.3:16125");
        assert_eq!(tracker.strikes("198.51.100.3:16125"), 0);
        assert!(!tracker
            .active_exclusions(base + Duration::from_secs(31))
            .contains("198.51.100.3:16125"));

        // Expired cooldowns are pruned automatically.
        assert!(tracker
            .active_exclusions(base + Duration::from_secs(500))
            .is_empty());
    }

    #[tokio::test]
    async fn assumeutxo_background_recovers_from_worker_panic_and_finalization_error() {
        for (label, fault) in [
            ("batch-panic", TestFaultKind::BatchPanic),
            ("finalize-error", TestFaultKind::FinalizeError),
            ("finalize-panic", TestFaultKind::FinalizePanic),
        ] {
            let dir = TempDirGuard::new(label);
            let src_dir = dir.path().join("src");
            let dst_dir = dir.path().join("dst");
            fs::create_dir_all(&src_dir).expect("src dir");
            fs::create_dir_all(&dst_dir).expect("dst dir");

            let (src_cs, params, flags, raw_blocks) = build_trustless_regtest_chain(&src_dir, 2);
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

            // Stage valid historical blocks locally so recovery completes offline.
            let mut stage_batch = WriteBatch::new();
            for (hash, raw) in &raw_blocks {
                dst_cs.store_unconnected_block_bytes(&mut stage_batch, hash, raw);
            }
            dst_cs.commit_batch(stage_batch).expect("stage blocks");

            // Pre-connect shadow blocks to snapshot height when testing finalization faults so
            // the session enters the `finalize_if_complete` path directly.
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let mismatch_detected = Arc::new(AtomicBool::new(false));
            let health = Arc::new(AssumeUtxoBgHealth::default());
            let mut cfg = make_bg_config(
                Arc::clone(&dst_cs),
                Arc::new(params),
                flags,
                dst_dir.clone(),
                shutdown_tx,
                shutdown_rx.clone(),
                Arc::clone(&mismatch_detected),
                Arc::clone(&health),
            );
            cfg.stall_warn_interval = Some(Duration::from_millis(25));
            cfg.test_fault_hook = Some(TestFaultHook::once(fault));

            if matches!(
                fault,
                TestFaultKind::FinalizeError | TestFaultKind::FinalizePanic
            ) {
                // Pre-populate the shadow store at snapshot height via an initial normal validator
                // run through height 1, or let Backend::Memory restart cleanly: note with
                // Backend::Memory, reopen starts fresh, so test the finalize fault by staging
                // Fjall shadow store!
                cfg.backend = Backend::Fjall;
                let state = dst_cs.assumeutxo_state().unwrap().unwrap();
                let shadow = open_shadow_chainstate(
                    Backend::Fjall,
                    &dst_dir.join(ASSUMEUTXO_VERIFY_DIR),
                    &state,
                    cfg.shutdown_tx.clone(),
                )
                .expect("open fjall shadow");
                let mut pre = BackgroundChainValidator::new(
                    Arc::clone(&dst_cs),
                    shadow,
                    cfg.params.as_ref().clone(),
                    cfg.flags.clone(),
                    state,
                )
                .expect("pre validator");
                for (_hash, raw) in &raw_blocks[..raw_blocks.len() - 1] {
                    let block = Block::consensus_decode(raw).expect("decode");
                    pre.validate_next_block(&block, Some(raw))
                        .expect("pre validate");
                }
                // Connect final block directly into shadow without calling finalize so the loop
                // enters `finalize_if_complete()`.
                let final_block = Block::consensus_decode(&raw_blocks[2].1).expect("decode final");
                let mut hdr_b = WriteBatch::new();
                pre.shadow_chainstate()
                    .insert_headers_batch_with_pow(
                        std::slice::from_ref(&final_block.header),
                        &cfg.params.consensus,
                        &mut hdr_b,
                        true,
                    )
                    .expect("hdr final");
                pre.shadow_chainstate()
                    .commit_batch(hdr_b)
                    .expect("commit hdr");
                let conn_b = pre
                    .shadow_chainstate()
                    .connect_block(
                        &final_block,
                        2,
                        cfg.params.as_ref(),
                        &cfg.flags,
                        false,
                        None,
                        None,
                        Some(&raw_blocks[2].1),
                        None,
                    )
                    .expect("connect final");
                pre.shadow_chainstate()
                    .commit_batch(conn_b)
                    .expect("commit final");
                pre.shadow_chainstate().sync().expect("sync shadow");
                drop(pre);
            }

            tokio::time::timeout(Duration::from_secs(10), assumeutxo_background_loop(cfg))
                .await
                .expect(
                    "validator must retry and recover cleanly instead of hanging or exiting stuck",
                );

            assert!(
                !mismatch_detected.load(Ordering::Acquire),
                "{label}: recovery must not falsely mark mismatch"
            );
            assert!(
                !*shutdown_rx.borrow(),
                "{label}: recovery must not trigger shutdown"
            );
            let final_state = dst_cs
                .assumeutxo_state()
                .expect("read final state")
                .expect("state present");
            assert_eq!(
                final_state.status,
                AssumeUtxoStatus::Verified,
                "{label}: validator must complete to Verified after retrying"
            );
            match fault {
                TestFaultKind::BatchPanic | TestFaultKind::FinalizePanic => {
                    assert!(
                        health.worker_panics() >= 1,
                        "{label}: expected recorded worker panic"
                    );
                }
                TestFaultKind::FinalizeError => {
                    assert!(
                        health.finalization_errors() >= 1,
                        "{label}: expected recorded finalization error"
                    );
                }
            }
            assert!(
                health.last_alert().is_none(),
                "{label}: alert should clear once Verified"
            );
        }
    }

    #[tokio::test]
    async fn assumeutxo_background_rotates_away_from_bad_peer_to_healthy_peer() {
        use std::sync::atomic::AtomicUsize;
        use tokio::net::TcpListener;

        let dir = TempDirGuard::new("peer-rotation");
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).expect("src dir");
        fs::create_dir_all(&dst_dir).expect("dst dir");

        let (src_cs, params, flags, raw_blocks) = build_trustless_regtest_chain(&src_dir, 2);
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

        // Build a malicious block payload for height 0 whose header hash still matches the
        // expected block hash, but whose body is stripped (non-committed MerkleMismatch error).
        let mut bad_blocks_map: HashMap<Hash256, Vec<u8>> = HashMap::new();
        let mut good_blocks_map: HashMap<Hash256, Vec<u8>> = HashMap::new();
        for (idx, (hash, raw)) in raw_blocks.iter().enumerate() {
            good_blocks_map.insert(*hash, raw.clone());
            if idx == 0 {
                let mut block = Block::consensus_decode(raw).expect("decode block 0");
                block.transactions.clear();
                let stripped = block.consensus_encode().expect("encode stripped block");
                assert_eq!(
                    BlockHeader::consensus_decode_prefix(&stripped)
                        .expect("header")
                        .hash(),
                    *hash
                );
                bad_blocks_map.insert(*hash, stripped);
            } else {
                bad_blocks_map.insert(*hash, raw.clone());
            }
        }

        let bad_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind bad peer");
        let bad_addr = bad_listener.local_addr().expect("bad addr");
        let good_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind good peer");
        let good_addr = good_listener.local_addr().expect("good addr");

        let header_peer_book = Arc::new(HeaderPeerBook::default());
        // Seed only the bad peer initially with a high score so it is always dialed first.
        for _ in 0..5 {
            header_peer_book.record_success(bad_addr);
        }

        let bad_hits = Arc::new(AtomicUsize::new(0));
        let good_hits = Arc::new(AtomicUsize::new(0));
        let magic = params.message_start;

        let bad_task = {
            let bad_hits = Arc::clone(&bad_hits);
            let header_peer_book = Arc::clone(&header_peer_book);
            tokio::spawn(async move {
                let registry = Arc::new(PeerRegistry::default());
                let net_totals = Arc::new(NetTotals::default());
                while let Ok((stream, remote)) = bad_listener.accept().await {
                    bad_hits.fetch_add(1, Ordering::SeqCst);
                    let mut peer = Peer::from_inbound(
                        stream,
                        remote,
                        magic,
                        PeerKind::Block,
                        Arc::clone(&registry),
                        Arc::clone(&net_totals),
                    );
                    if peer.handshake(1000).await.is_err() {
                        continue;
                    }
                    // Register the healthy backup peer once the bad peer is contacted so rotation
                    // deterministically switches from bad_addr -> good_addr.
                    header_peer_book.record_success(good_addr);
                    while let Ok((cmd, payload)) = peer.read_message().await {
                        if cmd == "getdata" {
                            let mut dec = fluxd_primitives::encoding::Decoder::new(&payload);
                            if let Ok(count) = dec.read_varint() {
                                for _ in 0..count {
                                    if dec.read_u32_le().is_err() {
                                        break;
                                    }
                                    let Ok(hash) = dec.read_hash_le() else {
                                        break;
                                    };
                                    if let Some(raw) = bad_blocks_map.get(&hash) {
                                        let _ = peer.send_message("block", raw).await;
                                    }
                                }
                            }
                        }
                    }
                }
            })
        };

        let good_task = {
            let good_hits = Arc::clone(&good_hits);
            tokio::spawn(async move {
                let registry = Arc::new(PeerRegistry::default());
                let net_totals = Arc::new(NetTotals::default());
                while let Ok((stream, remote)) = good_listener.accept().await {
                    good_hits.fetch_add(1, Ordering::SeqCst);
                    let mut peer = Peer::from_inbound(
                        stream,
                        remote,
                        magic,
                        PeerKind::Block,
                        Arc::clone(&registry),
                        Arc::clone(&net_totals),
                    );
                    if peer.handshake(1000).await.is_err() {
                        continue;
                    }
                    while let Ok((cmd, payload)) = peer.read_message().await {
                        if cmd == "getdata" {
                            let mut dec = fluxd_primitives::encoding::Decoder::new(&payload);
                            if let Ok(count) = dec.read_varint() {
                                for _ in 0..count {
                                    if dec.read_u32_le().is_err() {
                                        break;
                                    }
                                    let Ok(hash) = dec.read_hash_le() else {
                                        break;
                                    };
                                    if let Some(raw) = good_blocks_map.get(&hash) {
                                        let _ = peer.send_message("block", raw).await;
                                    }
                                }
                            }
                        }
                    }
                }
            })
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mismatch_detected = Arc::new(AtomicBool::new(false));
        let health = Arc::new(AssumeUtxoBgHealth::default());
        let mut cfg = make_bg_config(
            Arc::clone(&dst_cs),
            Arc::new(params),
            flags,
            dst_dir,
            shutdown_tx,
            shutdown_rx.clone(),
            Arc::clone(&mismatch_detected),
            Arc::clone(&health),
        );
        cfg.header_peer_book = header_peer_book;
        cfg.stall_warn_interval = Some(Duration::from_millis(50));

        tokio::time::timeout(Duration::from_secs(10), assumeutxo_background_loop(cfg))
            .await
            .expect("background loop should rotate to healthy peer and verify cleanly");

        bad_task.abort();
        good_task.abort();

        assert!(
            !mismatch_detected.load(Ordering::Acquire),
            "altered non-committed block from bad peer must never latch mismatch"
        );
        assert!(
            !*shutdown_rx.borrow(),
            "altered non-committed block from bad peer must never trigger fail-closed shutdown"
        );
        assert_eq!(
            bad_hits.load(Ordering::SeqCst),
            1,
            "bad peer must be excluded after first rejection and not redialed"
        );
        assert!(
            good_hits.load(Ordering::SeqCst) >= 1,
            "validator must rotate to the healthy peer"
        );
        assert!(
            health.peer_rotations() >= 1,
            "expected at least one recorded peer rotation"
        );
        let final_state = dst_cs
            .assumeutxo_state()
            .expect("read final state")
            .expect("state present");
        assert_eq!(
            final_state.status,
            AssumeUtxoStatus::Verified,
            "validator must reach Verified after rotating to healthy peer"
        );
    }
}
