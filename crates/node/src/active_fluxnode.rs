//! Active FluxNode lifecycle management (`fluxnode=1` / `zelnode=1`).
//!
//! Mirrors C++ `fluxd` `src/fluxnode/activefluxnode.cpp` and `src/fluxnode/benchmarks.cpp`:
//! - Validates `fluxnodeprivkey`, `fluxnodeoutpoint`, and `fluxnodeindex` on startup.
//! - Ensures `fluxbenchd` is running (unless `arcane=1` or regtest/bypass mode).
//! - Watches the deterministic FluxNode list at every new block and automatically builds,
//!   operator-signs, benchmark-signs (via `fluxbench-cli signfluxnodetransaction`), validates,
//!   commits to mempool, and broadcasts `INITIAL_CONFIRM` and `UPDATE_CONFIRM` transactions.
//! - Exposes live runtime state for `getfluxnodestatus`, `getmininginfo`, and `PONMinter`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::constants::{
    FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V1, FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V2,
    FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V3,
};
use fluxd_consensus::params::{ChainParams, ConsensusParams, Network};
use fluxd_consensus::upgrades::{network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus};
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{
    FluxnodeConfirmTx, FluxnodeTx, FluxnodeTxV5, FluxnodeTxV6, Transaction,
    FLUXNODE_TX_UPGRADEABLE_VERSION, FLUXNODE_TX_VERSION,
};
use fluxd_primitives::wif_to_secret_key;
use fluxd_script::message::{signed_message_hash, verify_signed_message};
use fluxd_storage::KeyValueStore;
#[cfg(test)]
use secp256k1::Secp256k1;
use secp256k1::{Message, PublicKey, SecretKey};
use serde_json::Value;
use tokio::sync::{broadcast, watch, Notify};
use zeroize::{Zeroize, Zeroizing};

use crate::mempool::{self, Mempool, MempoolPolicy};
use crate::stats::hash256_to_hex;

pub const FLUXNODE_UPDATE_INITIAL_CONFIRM: u8 = 0;
pub const FLUXNODE_UPDATE_CONFIRM: u8 = 1;

const BENCH_CLI_TIMEOUT: Duration = Duration::from_secs(15);
const BENCH_STOP_CLI_TIMEOUT: Duration = Duration::from_secs(3);
const BENCH_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(5);
const MAX_BENCH_CLI_OUTPUT_BYTES: usize = 256 * 1024;
const ACTIVE_POLL_INTERVAL_SECS: u64 = 5;
const INITIAL_CONFIRM_RETRY_BLOCKS: i32 = 3;

/// Configuration parsed from `flux.conf` / CLI (`fluxnode*` or legacy `zelnode*` keys).
#[derive(Clone, Default)]
pub struct ActiveFluxnodeConfig {
    pub enabled: bool,
    pub privkey_wif: Option<Zeroizing<String>>,
    pub outpoint_hash: Option<String>,
    pub outpoint_index: Option<u32>,
    pub arcane: bool,
    pub pon_minter: bool,
    pub fluxbench_daemon_path: Option<PathBuf>,
    pub fluxbench_cli_path: Option<PathBuf>,
}

impl ActiveFluxnodeConfig {
    /// Zeroizes and clears the plaintext operator WIF from configuration after key init.
    pub fn clear_secret(&mut self) {
        self.privkey_wif = None;
    }
}

impl std::fmt::Debug for ActiveFluxnodeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveFluxnodeConfig")
            .field("enabled", &self.enabled)
            .field(
                "privkey_wif",
                &self.privkey_wif.as_ref().map(|_| "<redacted>"),
            )
            .field("outpoint_hash", &self.outpoint_hash)
            .field("outpoint_index", &self.outpoint_index)
            .field("arcane", &self.arcane)
            .field("pon_minter", &self.pon_minter)
            .field("fluxbench_daemon_path", &self.fluxbench_daemon_path)
            .field("fluxbench_cli_path", &self.fluxbench_cli_path)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ActiveFluxnodeRuntimeStatus {
    pub last_tried_confirm_height: i32,
    pub last_confirm_txid: Option<Hash256>,
    pub last_error: Option<String>,
    pub last_slot_checked: u32,
    pub last_rank: Option<usize>,
}

/// Validated active FluxNode operator identity.
pub struct ActiveFluxnodeIdentity {
    secret_bytes: [u8; 32],
    compressed: bool,
    pub public_key_bytes: Vec<u8>,
    pub collateral: OutPoint,
    pub arcane: bool,
    pub pon_minter_enabled: bool,
    pub fluxbench_daemon_path: Option<PathBuf>,
    pub fluxbench_cli_path: Option<PathBuf>,
    pon_minter_running: AtomicBool,
    pon_minter_halt: std::sync::OnceLock<&'static str>,
    pon_blocks_minted: AtomicU64,
    runtime: Mutex<ActiveFluxnodeRuntimeStatus>,
    managed_bench_child: Mutex<Option<Child>>,
}

impl Drop for ActiveFluxnodeIdentity {
    fn drop(&mut self) {
        self.secret_bytes.zeroize();
        if let Ok(mut guard) = self.managed_bench_child.lock() {
            if let Some(mut child) = guard.take() {
                reap_or_kill_child(&mut child);
            }
        }
    }
}

impl std::fmt::Debug for ActiveFluxnodeIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveFluxnodeIdentity")
            .field("collateral", &self.collateral)
            .field("compressed", &self.compressed)
            .field("arcane", &self.arcane)
            .field("pon_minter_enabled", &self.pon_minter_enabled)
            .finish_non_exhaustive()
    }
}

impl ActiveFluxnodeIdentity {
    pub fn from_config(cfg: &ActiveFluxnodeConfig, network: Network) -> Result<Self, String> {
        let hash_hex = cfg
            .outpoint_hash
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "Invalid fluxnode outpoint data. Assign fluxnodeoutpoint and fluxnodeindex."
                    .to_string()
            })?;
        let index = cfg.outpoint_index.ok_or_else(|| {
            "Invalid fluxnode outpoint data. Assign fluxnodeoutpoint and fluxnodeindex.".to_string()
        })?;
        let hash = parse_hash256_display_hex(hash_hex)?;
        if hash == [0u8; 32] {
            return Err(
                "Invalid fluxnode outpoint data. Assign fluxnodeoutpoint and fluxnodeindex."
                    .to_string(),
            );
        }
        let collateral = OutPoint { hash, index };

        let wif = cfg
            .privkey_wif
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "You must specify a fluxnodeprivkey in the configuration.".to_string()
            })?;
        let (secret_bytes_raw, compressed) = wif_to_secret_key(wif, network).map_err(|_| {
            "Invalid fluxnodeprivkey. Please check WIF format and network.".to_string()
        })?;
        let secret_bytes = Zeroizing::new(secret_bytes_raw);
        let secret = SecretKey::from_slice(&*secret_bytes)
            .map_err(|_| "Invalid fluxnodeprivkey scalar.".to_string())?;
        let secp = crate::crypto_rng::randomized_secp();
        let pubkey = PublicKey::from_secret_key(secp, &secret);
        let public_key_bytes = if compressed {
            pubkey.serialize().to_vec()
        } else {
            pubkey.serialize_uncompressed().to_vec()
        };

        let fluxbench_daemon_path = validate_configured_binary_path(
            cfg.fluxbench_daemon_path.as_deref(),
            "fluxbenchdpath",
        )?;
        let fluxbench_cli_path =
            validate_configured_binary_path(cfg.fluxbench_cli_path.as_deref(), "fluxbenchclipath")?;

        Ok(Self {
            secret_bytes: *secret_bytes,
            compressed,
            public_key_bytes,
            collateral,
            arcane: cfg.arcane,
            pon_minter_enabled: cfg.pon_minter,
            fluxbench_daemon_path,
            fluxbench_cli_path,
            pon_minter_running: AtomicBool::new(false),
            pon_minter_halt: std::sync::OnceLock::new(),
            pon_blocks_minted: AtomicU64::new(0),
            runtime: Mutex::new(ActiveFluxnodeRuntimeStatus {
                last_tried_confirm_height: -100,
                ..Default::default()
            }),
            managed_bench_child: Mutex::new(None),
        })
    }

    pub fn secret_key(&self) -> Result<SecretKey, String> {
        SecretKey::from_slice(&self.secret_bytes)
            .map_err(|_| "active fluxnode secret key invalid".to_string())
    }

    /// Signs a 32-byte PON block header hash with low-S normalized DER ECDSA,
    /// matching C++ `CKey::Sign(blockHash, block.vchBlockSig)`.
    pub fn sign_pon_block_hash(&self, block_hash: &Hash256) -> Result<Vec<u8>, String> {
        let secret = self.secret_key()?;
        let msg = Message::from_digest(*block_hash);
        let mut sig = crate::crypto_rng::sign_ecdsa_hedged(&msg, &secret)?;
        sig.normalize_s();
        Ok(sig.serialize_der().to_vec())
    }

    /// Signs a FluxNode operator message using compact recoverable ECDSA,
    /// matching C++ `CObfuScationSigner::SignMessage` / `verify_signed_message`.
    pub fn sign_fluxnode_message(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        let secret = self.secret_key()?;
        let digest = signed_message_hash(message);
        let msg = Message::from_digest(digest);
        let rec_sig = crate::crypto_rng::sign_ecdsa_recoverable_hedged(&msg, &secret)?;
        let (rec_id, compact) = rec_sig.serialize_compact();
        let header = 27u8
            .checked_add(rec_id.to_i32() as u8)
            .and_then(|v| v.checked_add(if self.compressed { 4 } else { 0 }))
            .ok_or_else(|| "recoverable signature header overflow".to_string())?;
        let mut out = Vec::with_capacity(65);
        out.push(header);
        out.extend_from_slice(&compact);
        verify_signed_message(&self.public_key_bytes, &out, message)
            .map_err(|err| format!("self-verify confirm signature failed: {err}"))?;
        Ok(out)
    }

    pub fn set_pon_minter_running(&self, running: bool) {
        self.pon_minter_running.store(running, Ordering::Release);
    }

    /// A halted minter can only be reset by loading a fresh identity at startup.
    /// Keep diagnostic paths and raw I/O errors in the local log only.
    pub fn halt_pon_minter(&self, reason: &'static str) {
        let _ = self.pon_minter_halt.set(reason);
        self.pon_minter_running.store(false, Ordering::Release);
    }

    pub fn pon_minter_halt_reason(&self) -> Option<&'static str> {
        self.pon_minter_halt.get().copied()
    }

    #[cfg(any(feature = "operator", test))]
    pub fn is_pon_minter_halted(&self) -> bool {
        self.pon_minter_halt_reason().is_some()
    }

    #[cfg(any(feature = "operator", test))]
    pub fn is_pon_minter_running(&self) -> bool {
        self.pon_minter_running.load(Ordering::Acquire) && !self.is_pon_minter_halted()
    }

    pub fn record_pon_block_minted(&self) {
        self.pon_blocks_minted.fetch_add(1, Ordering::Relaxed);
    }

    pub fn pon_blocks_minted(&self) -> u64 {
        self.pon_blocks_minted.load(Ordering::Relaxed)
    }

    pub fn update_slot_status(&self, slot: u32, rank: Option<usize>) {
        if let Ok(mut guard) = self.runtime.lock() {
            guard.last_slot_checked = slot;
            guard.last_rank = rank;
        }
    }

    pub fn runtime_snapshot(&self) -> ActiveFluxnodeRuntimeStatus {
        self.runtime
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn set_last_error(&self, err: impl Into<String>) {
        if let Ok(mut guard) = self.runtime.lock() {
            guard.last_error = Some(err.into());
        }
    }

    fn clear_last_error(&self) {
        if let Ok(mut guard) = self.runtime.lock() {
            guard.last_error = None;
        }
    }

    fn set_managed_bench_child(&self, child: Child) {
        if let Ok(mut guard) = self.managed_bench_child.lock() {
            if let Some(mut previous) = guard.replace(child) {
                reap_or_kill_child(&mut previous);
            }
        }
    }

    fn take_managed_bench_child(&self) -> Option<Child> {
        self.managed_bench_child
            .lock()
            .ok()
            .and_then(|mut guard| guard.take())
    }

    fn has_live_managed_bench_child(&self) -> bool {
        let Ok(mut guard) = self.managed_bench_child.lock() else {
            return false;
        };
        let Some(child) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(_)) => {
                *guard = None;
                false
            }
            Ok(None) => true,
            Err(_) => {
                *guard = None;
                false
            }
        }
    }
}

/// Exact C++ operator confirmation message (`src/fluxnode/activefluxnode.cpp:309`).
pub fn confirm_operator_message(confirm: &FluxnodeConfirmTx) -> Vec<u8> {
    let hash_hex = hash256_to_hex(&confirm.collateral.hash);
    let prefix = &hash_hex[..10];
    let outpoint = format!("COutPoint({prefix}, {})", confirm.collateral.index);
    let mut msg = String::with_capacity(outpoint.len() + 32);
    msg.push_str(&outpoint);
    msg.push_str(&confirm.collateral.index.to_string());
    msg.push_str(&confirm.update_type.to_string());
    msg.push_str(&confirm.sig_time.to_string());
    msg.into_bytes()
}

/// Determines whether the active node's deterministic FluxNode record requires an
/// `INITIAL_CONFIRM` (`0`) or `UPDATE_CONFIRM` (`1`) at `current_height`, matching
/// C++ `FluxnodeCache::CheckIfNeedsNextConfirm` (`src/fluxnode/fluxnode.cpp:669-688`).
pub fn needed_confirm_update_type(
    record: &FluxnodeRecord,
    current_height: i32,
    consensus: &ConsensusParams,
) -> Option<u8> {
    match record.status {
        FluxnodeStatus::Started => Some(FLUXNODE_UPDATE_INITIAL_CONFIRM),
        FluxnodeStatus::Confirmed => {
            let min_interval =
                if network_upgrade_active(current_height, &consensus.upgrades, UpgradeIndex::Pon) {
                    FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V3
                } else if network_upgrade_active(
                    current_height,
                    &consensus.upgrades,
                    UpgradeIndex::Halving,
                ) {
                    FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V2
                } else {
                    FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V1
                };
            let delta = current_height.saturating_sub(record.last_confirmed_height as i32);
            if delta > min_interval {
                Some(FLUXNODE_UPDATE_CONFIRM)
            } else {
                None
            }
        }
        FluxnodeStatus::DosProtection => None,
    }
}

/// Builds and operator-signs a deterministic FluxNode confirmation transaction ready
/// to be passed to `fluxbench-cli signfluxnodetransaction`.
pub fn build_operator_signed_confirm_tx(
    identity: &ActiveFluxnodeIdentity,
    record: &FluxnodeRecord,
    update_type: u8,
    sig_time: u32,
    height: i32,
    consensus: &ConsensusParams,
) -> Result<Transaction, String> {
    let mut confirm = FluxnodeConfirmTx {
        collateral: identity.collateral.clone(),
        sig_time,
        benchmark_tier: 0,
        benchmark_sig_time: 0,
        update_type,
        ip: String::new(),
        ip_raw: None,
        sig: Vec::new(),
        benchmark_sig: Vec::new(),
    };
    let msg = confirm_operator_message(&confirm);
    confirm.sig = identity.sign_fluxnode_message(&msg)?;

    let use_v6 = record.p2sh_script.is_some()
        || record.delegates.is_some()
        || network_upgrade_active(height, &consensus.upgrades, UpgradeIndex::P2ShNodes);
    let (version, fluxnode) = if use_v6 {
        (
            FLUXNODE_TX_UPGRADEABLE_VERSION,
            Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm))),
        )
    } else {
        (
            FLUXNODE_TX_VERSION,
            Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(confirm))),
        )
    };

    Ok(Transaction {
        f_overwintered: false,
        version,
        version_group_id: 0,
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
        fluxnode,
    })
}

fn mempool_has_fluxnode_tx_for_collateral(mempool: &Mempool, collateral: &OutPoint) -> bool {
    mempool.fluxnode_tx_for_collateral(collateral).is_some()
}

pub(crate) fn validate_configured_binary_path(
    path: Option<&Path>,
    label: &str,
) -> Result<Option<PathBuf>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(format!(
            "Invalid {label}: must be an absolute path to a benchmark binary (refusing relative path '{}')",
            path.display()
        ));
    }
    Ok(Some(path.to_path_buf()))
}

fn is_regular_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_bench_binary_in(
    explicit_path: Option<&Path>,
    exe_dir: Option<&Path>,
    path_var: Option<&OsStr>,
    names: &[&str],
) -> Option<PathBuf> {
    if let Some(explicit) = explicit_path {
        if explicit.is_absolute() && is_regular_executable_file(explicit) {
            return Some(explicit.to_path_buf());
        }
        return None;
    }
    if let Some(dir) = exe_dir {
        if dir.is_absolute() {
            for name in names {
                let candidate = dir.join(name);
                if is_regular_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            // Skip empty or relative PATH entries (such as "" or ".") so benchmark
            // binaries are never resolved from the current working directory.
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            for name in names {
                let candidate = dir.join(name);
                if is_regular_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn find_bench_binary(explicit_path: Option<&Path>, names: &[&str]) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path_var = std::env::var_os("PATH");
    find_bench_binary_in(
        explicit_path,
        exe_dir.as_deref(),
        path_var.as_deref(),
        names,
    )
}

/// Canonical network CLI flag passed to `fluxbenchd` / `fluxbench-cli`
/// (`-testnet` on testnet, `-regtest` on regtest, omitted on mainnet).
pub fn bench_network_arg(network: Network) -> Option<&'static str> {
    match network {
        Network::Testnet => Some("-testnet"),
        Network::Regtest => Some("-regtest"),
        Network::Mainnet => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BenchCliOutput {
    stdout: String,
    stderr: String,
}

fn read_pipe_bounded<R: Read>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut exceeded = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if !exceeded {
                    let remaining = max_bytes.saturating_sub(out.len());
                    if n <= remaining {
                        out.extend_from_slice(&chunk[..n]);
                    } else {
                        out.extend_from_slice(&chunk[..remaining]);
                        exceeded = true;
                    }
                }
                // Keep draining after hitting the cap so the child process can never
                // block on a full OS pipe buffer (>64 KiB) before exiting.
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (out, exceeded)
}

fn run_command_capture(
    cmd: &mut Command,
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<BenchCliOutput, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn fluxbench-cli: {err}"))?;
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("fluxbench-cli stdout unavailable".to_string());
        }
    };
    let stderr = match child.stderr.take() {
        Some(stderr) => stderr,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("fluxbench-cli stderr unavailable".to_string());
        }
    };

    // Drain stdout and stderr concurrently on dedicated threads so >64 KiB on either
    // stream can never fill an OS pipe buffer and deadlock the child process.
    let stdout_reader = std::thread::spawn(move || read_pipe_bounded(stdout, max_output_bytes));
    let stderr_reader = std::thread::spawn(move || read_pipe_bounded(stderr, max_output_bytes));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("fluxbench-cli timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("fluxbench-cli wait failed: {err}"));
            }
        }
    };

    let (stdout_buf, stdout_exceeded) = stdout_reader
        .join()
        .map_err(|_| "fluxbench-cli stdout reader thread panicked".to_string())?;
    let (stderr_buf, stderr_exceeded) = stderr_reader
        .join()
        .map_err(|_| "fluxbench-cli stderr reader thread panicked".to_string())?;

    let stdout_text = String::from_utf8_lossy(&stdout_buf).trim().to_string();
    let mut stderr_text = String::from_utf8_lossy(&stderr_buf).trim().to_string();
    if stderr_exceeded {
        if !stderr_text.is_empty() {
            stderr_text.push(' ');
        }
        stderr_text.push_str("[stderr truncated]");
    }

    if stdout_exceeded {
        return if stderr_text.is_empty() {
            Err("fluxbench-cli output exceeded safety cap".to_string())
        } else {
            Err(format!(
                "fluxbench-cli output exceeded safety cap (stderr: {stderr_text})"
            ))
        };
    }

    if !status.success() {
        let detail = match (stdout_text.is_empty(), stderr_text.is_empty()) {
            (true, true) => String::new(),
            (false, true) => format!(": {stdout_text}"),
            (true, false) => format!(": stderr: {stderr_text}"),
            (false, false) => format!(": {stdout_text} (stderr: {stderr_text})"),
        };
        return Err(format!("fluxbench-cli exited with {status}{detail}"));
    }

    Ok(BenchCliOutput {
        stdout: stdout_text,
        stderr: stderr_text,
    })
}

fn run_bench_cli_with_timeout(
    explicit_cli_path: Option<&Path>,
    network: Network,
    args: &[&str],
    timeout: Duration,
) -> Result<BenchCliOutput, String> {
    let cli = find_bench_binary(explicit_cli_path, &["fluxbench-cli", "zelbench-cli"])
        .ok_or_else(|| "fluxbench-cli not found".to_string())?;
    let mut cmd = Command::new(cli);
    if let Some(arg) = bench_network_arg(network) {
        cmd.arg(arg);
    }
    cmd.args(args);
    run_command_capture(&mut cmd, timeout, MAX_BENCH_CLI_OUTPUT_BYTES)
}

fn run_bench_cli(
    explicit_cli_path: Option<&Path>,
    network: Network,
    args: &[&str],
) -> Result<BenchCliOutput, String> {
    run_bench_cli_with_timeout(explicit_cli_path, network, args, BENCH_CLI_TIMEOUT)
}

fn is_fluxbenchd_online_with_path(explicit_cli_path: Option<&Path>, network: Network) -> bool {
    let Ok(output) = run_bench_cli(explicit_cli_path, network, &["getstatus", "true"]) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&output.stdout) else {
        if !output.stderr.is_empty() {
            log_debug!(
                "Active FluxNode: failed to parse fluxbench-cli getstatus output (stderr: {})",
                output.stderr
            );
        }
        return false;
    };
    matches!(value.get("status").and_then(Value::as_str), Some("online"))
}

#[allow(dead_code)]
pub fn is_fluxbenchd_online(network: Network) -> bool {
    let explicit_cli_path =
        crate::active_fluxnode().and_then(|id| id.fluxbench_cli_path.as_deref());
    is_fluxbenchd_online_with_path(explicit_cli_path, network)
}

fn reap_or_kill_child(child: &mut Child) {
    match child.try_wait() {
        Ok(Some(_)) => {}
        _ => {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_child_exit(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return false,
        }
    }
}

fn stop_managed_child_with_graceful<F>(
    child: &mut Child,
    grace_period: Duration,
    send_graceful_stop: F,
) where
    F: FnOnce() -> bool,
{
    match child.try_wait() {
        Ok(Some(status)) => {
            log_debug!("Active FluxNode: managed fluxbenchd already exited ({status})");
            return;
        }
        Ok(None) => {}
        Err(err) => {
            log_warn!("Active FluxNode: failed to check managed fluxbenchd status: {err}");
        }
    }

    let stop_sent = send_graceful_stop();
    let wait_budget = if stop_sent {
        grace_period
    } else {
        grace_period.min(Duration::from_millis(250))
    };
    if wait_for_child_exit(child, wait_budget) {
        log_info!("Active FluxNode: managed fluxbenchd stopped gracefully");
        return;
    }

    log_warn!("Active FluxNode: managed fluxbenchd did not exit gracefully; killing");
    let _ = child.kill();
    let _ = child.wait();
}

fn stop_managed_child(
    child: &mut Child,
    explicit_cli_path: Option<&Path>,
    network: Network,
    grace_period: Duration,
) {
    stop_managed_child_with_graceful(child, grace_period, || {
        run_bench_cli_with_timeout(
            explicit_cli_path,
            network,
            &["stop"],
            BENCH_STOP_CLI_TIMEOUT,
        )
        .is_ok()
    });
}

/// Gracefully stops and reaps the `fluxbenchd` child process spawned by `ensure_fluxbenchd_started`
/// (if this node spawned and manages it), falling back to kill+wait after a short grace period.
pub fn stop_managed_fluxbenchd(identity: &ActiveFluxnodeIdentity, network: Network) {
    let Some(mut child) = identity.take_managed_bench_child() else {
        return;
    };
    stop_managed_child(
        &mut child,
        identity.fluxbench_cli_path.as_deref(),
        network,
        BENCH_SHUTDOWN_GRACE_PERIOD,
    );
}

/// Ensures `fluxbenchd` is running when starting in `fluxnode=1` mode (skipped on ArcaneOS
/// where systemd manages `fluxbenchd`, skipped on regtest, and refused while `--tor`/`--proxy`
/// privacy mode is active because `fluxbenchd` performs direct clearnet benchmark connections).
pub fn ensure_fluxbenchd_started(identity: &ActiveFluxnodeIdentity, network: Network) {
    ensure_fluxbenchd_started_with_proxy_flag(
        identity,
        network,
        crate::configured_p2p_proxy().is_some(),
    );
}

fn ensure_fluxbenchd_started_with_proxy_flag(
    identity: &ActiveFluxnodeIdentity,
    network: Network,
    proxy_active: bool,
) -> bool {
    if identity.arcane || network == Network::Regtest {
        return false;
    }
    if proxy_active {
        let msg = "refusing to auto-launch fluxbenchd while --tor/--proxy privacy mode is active (fluxbenchd makes direct clearnet benchmark connections)";
        log_warn!("Active FluxNode: {msg}");
        identity.set_last_error(msg);
        return false;
    }
    if is_fluxbenchd_online_with_path(identity.fluxbench_cli_path.as_deref(), network) {
        log_info!("Active FluxNode: fluxbenchd is online");
        return false;
    }
    if identity.has_live_managed_bench_child() {
        log_info!("Active FluxNode: managed fluxbenchd process is already running");
        return false;
    }
    let Some(daemon) = find_bench_binary(
        identity.fluxbench_daemon_path.as_deref(),
        &["fluxbenchd", "zelbenchd"],
    ) else {
        log_warn!(
            "Active FluxNode: fluxbenchd binary not found in configured path, executable directory, or absolute PATH entries; auto-confirm will retry once fluxbenchd is started"
        );
        return false;
    };
    let mut cmd = Command::new(&daemon);
    if let Some(arg) = bench_network_arg(network) {
        cmd.arg(arg);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(child) => {
            identity.set_managed_bench_child(child);
            log_info!("Active FluxNode: launched {}", daemon.display());
            std::thread::sleep(Duration::from_secs(4));
            if is_fluxbenchd_online_with_path(identity.fluxbench_cli_path.as_deref(), network) {
                log_info!("Active FluxNode: fluxbenchd came online");
            } else {
                log_warn!("Active FluxNode: fluxbenchd is still initializing");
            }
            true
        }
        Err(err) => {
            log_warn!(
                "Active FluxNode: failed to start {}: {err}",
                daemon.display()
            );
            false
        }
    }
}

fn decode_benchmark_tx_hex(raw_hex: &str) -> Result<Transaction, String> {
    let trimmed = raw_hex.trim();
    if trimmed.is_empty() {
        return Err("fluxbench-cli response missing signed transaction hex".to_string());
    }
    if !trimmed.len().is_multiple_of(2) {
        return Err("fluxbench-cli response has odd hex length".to_string());
    }
    if !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid fluxbench-cli response: expected JSON or hex transaction".to_string());
    }
    let bytes = hex_decode(trimmed)?;
    Transaction::consensus_decode(&bytes)
        .map_err(|err| format!("failed to decode benchmark-signed transaction: {err}"))
}

/// Parses the response returned by `fluxbench-cli signfluxnodetransaction <hex>`.
///
/// Supports both JSON output (`{"status": "complete", "hex": "..."}`, `{"hex": "..."}`, or a
/// JSON-quoted hex string) and bare hex transaction output accepted by C++ `fluxd`
/// (`src/fluxnode/benchmarks.cpp:269`).
pub fn parse_benchmark_sign_response(response: &str) -> Result<Transaction, String> {
    let trimmed = response.trim();
    if trimmed.is_empty() {
        return Err("empty fluxbench-cli response".to_string());
    }
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("invalid fluxbench-cli JSON response: {err}"))?;
        if let Some(status) = value.get("status").and_then(Value::as_str) {
            if status != "complete" {
                return Err(format!(
                    "Benchmarking hasn't completed yet (current status: {status})"
                ));
            }
        }
        let hex_str = value
            .get("hex")
            .and_then(Value::as_str)
            .ok_or_else(|| "fluxbench-cli response missing signed transaction hex".to_string())?;
        return decode_benchmark_tx_hex(hex_str);
    }
    if trimmed.starts_with('"') {
        let hex_str: String = serde_json::from_str(trimmed)
            .map_err(|err| format!("invalid fluxbench-cli JSON string response: {err}"))?;
        return decode_benchmark_tx_hex(&hex_str);
    }
    decode_benchmark_tx_hex(trimmed)
}

fn parse_benchmark_sign_output(output: &BenchCliOutput) -> Result<Transaction, String> {
    parse_benchmark_sign_response(&output.stdout).map_err(|err| {
        if output.stderr.is_empty() {
            err
        } else {
            format!("{err} (stderr: {})", output.stderr)
        }
    })
}

/// Verifies that the benchmark-signed confirmation transaction preserves every outer transaction
/// field and every operator-signed FluxNode confirmation field (version, FluxNode payload type,
/// collateral outpoint, update type, sig_time, and operator signature) so a compromised or buggy
/// benchmark binary cannot tamper with operator-signed fields before broadcast.
pub fn verify_benchmark_signed_confirm_tx(
    expected: &Transaction,
    signed: &Transaction,
    operator_pubkey: &[u8],
) -> Result<(), String> {
    if signed.f_overwintered != expected.f_overwintered {
        return Err("benchmark-signed confirm tx modified f_overwintered flag".to_string());
    }
    if signed.version != expected.version {
        return Err(format!(
            "benchmark-signed confirm tx modified version (expected {}, got {})",
            expected.version, signed.version
        ));
    }
    if signed.version_group_id != expected.version_group_id {
        return Err("benchmark-signed confirm tx modified version_group_id".to_string());
    }
    if signed.vin != expected.vin || signed.vout != expected.vout {
        return Err(
            "benchmark-signed confirm tx modified transaction inputs or outputs".to_string(),
        );
    }
    if signed.lock_time != expected.lock_time
        || signed.expiry_height != expected.expiry_height
        || signed.value_balance != expected.value_balance
    {
        return Err(
            "benchmark-signed confirm tx modified lock_time, expiry_height, or value_balance"
                .to_string(),
        );
    }
    if signed.shielded_spends != expected.shielded_spends
        || signed.shielded_outputs != expected.shielded_outputs
        || signed.join_splits != expected.join_splits
        || signed.join_split_pub_key != expected.join_split_pub_key
        || signed.join_split_sig != expected.join_split_sig
        || signed.binding_sig != expected.binding_sig
    {
        return Err("benchmark-signed confirm tx modified shielded transaction fields".to_string());
    }

    let (expected_confirm, signed_confirm) = match (&expected.fluxnode, &signed.fluxnode) {
        (
            Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(exp))),
            Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(got))),
        )
        | (
            Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(exp))),
            Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(got))),
        ) => (exp, got),
        (Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(_))), _) => {
            return Err(
                "benchmark-signed confirm tx changed fluxnode payload type (expected v5 confirm)"
                    .to_string(),
            );
        }
        (Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(_))), _) => {
            return Err(
                "benchmark-signed confirm tx changed fluxnode payload type (expected v6 confirm)"
                    .to_string(),
            );
        }
        _ => {
            return Err("expected operator-signed confirm fluxnode transaction".to_string());
        }
    };

    if signed_confirm.collateral != expected_confirm.collateral {
        return Err("benchmark-signed confirm tx modified collateral outpoint".to_string());
    }
    if signed_confirm.update_type != expected_confirm.update_type {
        return Err(format!(
            "benchmark-signed confirm tx modified update_type (expected {}, got {})",
            expected_confirm.update_type, signed_confirm.update_type
        ));
    }
    if signed_confirm.sig_time != expected_confirm.sig_time {
        return Err(format!(
            "benchmark-signed confirm tx modified sig_time (expected {}, got {})",
            expected_confirm.sig_time, signed_confirm.sig_time
        ));
    }
    if expected_confirm.sig.is_empty() || signed_confirm.sig != expected_confirm.sig {
        return Err("benchmark-signed confirm tx modified operator signature".to_string());
    }
    if signed_confirm.benchmark_sig.is_empty() {
        return Err("benchmark-signed confirm tx missing benchmark signature".to_string());
    }
    if !(1..=3).contains(&signed_confirm.benchmark_tier) {
        return Err(format!(
            "benchmark-signed confirm tx has invalid benchmark tier ({})",
            signed_confirm.benchmark_tier
        ));
    }

    let operator_msg = confirm_operator_message(signed_confirm);
    verify_signed_message(operator_pubkey, &signed_confirm.sig, &operator_msg).map_err(|err| {
        format!("benchmark-signed confirm tx operator signature verification failed: {err}")
    })?;

    Ok(())
}

fn sign_confirm_with_fluxbench(
    identity: &ActiveFluxnodeIdentity,
    tx: &Transaction,
    params: &ChainParams,
) -> Result<Transaction, String> {
    // Chainstate validation (`crates/chainstate/src/state.rs:2725` and `:2899`) requires a
    // non-empty `benchmark_sig` verifiable against `params.fluxnode.benchmarking_public_keys`
    // on all networks, including regtest (`REGTEST_BENCHMARKING_KEYS`). Always sign via
    // `fluxbench-cli` (with `-regtest` on regtest) instead of fabricating an empty-signature
    // confirm tx that mempool validation would reject.
    if !is_fluxbenchd_online_with_path(identity.fluxbench_cli_path.as_deref(), params.network) {
        if params.network == Network::Regtest {
            return Err(
                "fluxbenchd is not running (regtest confirm transactions require fluxbenchd -regtest for a valid benchmark signature)"
                    .to_string(),
            );
        }
        return Err("fluxbenchd is not running".to_string());
    }
    let raw = tx
        .consensus_encode()
        .map_err(|err| format!("failed to encode confirm tx: {err}"))?;
    let hex_str = hex_encode(&raw);
    let output = run_bench_cli(
        identity.fluxbench_cli_path.as_deref(),
        params.network,
        &["signfluxnodetransaction", &hex_str],
    )?;
    let signed_tx = parse_benchmark_sign_output(&output)?;
    verify_benchmark_signed_confirm_tx(tx, &signed_tx, &identity.public_key_bytes)?;
    Ok(signed_tx)
}

/// Evaluates whether the active FluxNode needs an `INITIAL_CONFIRM` or `UPDATE_CONFIRM`
/// transaction at the current chain tip and, if so, signs and broadcasts it.
#[allow(clippy::too_many_arguments)]
pub fn try_manage_active_fluxnode<S: KeyValueStore>(
    identity: &ActiveFluxnodeIdentity,
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    params: &ChainParams,
    flags: &ValidationFlags,
    tx_announce: &broadcast::Sender<Hash256>,
) -> Result<Option<Hash256>, String> {
    let Some(best_block) = chainstate.best_block().map_err(|err| err.to_string())? else {
        return Ok(None);
    };
    let best_header_height = chainstate
        .best_header()
        .map_err(|err| err.to_string())?
        .map(|h| h.height)
        .unwrap_or(best_block.height);
    // Do not attempt confirmations while still in IBD.
    if crate::sync_gate::Activity::Confirm.waiting(
        &params.consensus,
        Some(&best_block),
        best_header_height,
    ) {
        return Ok(None);
    }

    let height = best_block.height;
    let Some(record) = chainstate
        .fluxnode_record(&identity.collateral)
        .map_err(|err| err.to_string())?
    else {
        return Ok(None);
    };

    let Some(update_type) = needed_confirm_update_type(&record, height, &params.consensus) else {
        return Ok(None);
    };

    // Skip if a FluxNode tx for our collateral is already in mempool (C++ activefluxnode.cpp:37).
    {
        let Ok(guard) = mempool.lock() else {
            return Err("mempool lock poisoned".to_string());
        };
        if mempool_has_fluxnode_tx_for_collateral(&guard, &identity.collateral) {
            return Ok(None);
        }
    }

    // Rate-limit retries to once every 4 blocks (C++ activefluxnode.cpp:45), without stalling
    // if a reorg rolled the tip height back below `last_tried`.
    let last_tried = identity.runtime_snapshot().last_tried_confirm_height;
    if height >= last_tried && height.saturating_sub(last_tried) <= INITIAL_CONFIRM_RETRY_BLOCKS {
        return Ok(None);
    }

    // Verify configured operator pubkey matches on-chain FluxNode record pubkey.
    if let Some(expected_pubkey) = chainstate
        .fluxnode_key_bytes(record.operator_pubkey)
        .map_err(|err| err.to_string())?
    {
        if expected_pubkey.as_ref() != identity.public_key_bytes.as_slice() {
            let msg = "configured fluxnodeprivkey does not match on-chain FluxNode operator pubkey";
            identity.set_last_error(msg);
            return Err(msg.to_string());
        }
    }

    let sig_time = unix_now_u32();
    let op_signed = build_operator_signed_confirm_tx(
        identity,
        &record,
        update_type,
        sig_time,
        height,
        &params.consensus,
    )?;

    let bench_signed = match sign_confirm_with_fluxbench(identity, &op_signed, params) {
        Ok(tx) => tx,
        Err(err) => {
            identity.set_last_error(err.clone());
            return Err(err);
        }
    };

    let raw = bench_signed
        .consensus_encode()
        .map_err(|err| format!("failed to encode benchmark-signed confirm tx: {err}"))?;
    let txid = bench_signed
        .txid()
        .map_err(|err| format!("failed to compute confirm txid: {err}"))?;

    let empty_prevouts = HashMap::new();
    let entry = mempool::build_mempool_entry(
        chainstate,
        &empty_prevouts,
        params,
        flags,
        mempool_policy,
        bench_signed,
        raw,
        false,
    )
    .map_err(|err| format!("confirm tx rejected by mempool validation: {err}"))?;

    {
        let mut guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        guard
            .insert(entry)
            .map_err(|err| format!("failed to insert confirm tx into mempool: {err}"))?;
    }
    let _ = tx_announce.send(txid);

    if let Ok(mut guard) = identity.runtime.lock() {
        guard.last_tried_confirm_height = height;
        guard.last_confirm_txid = Some(txid);
        guard.last_error = None;
    }
    identity.clear_last_error();
    log_info!(
        "Active FluxNode: broadcast {} confirm tx {} at height {}",
        if update_type == FLUXNODE_UPDATE_INITIAL_CONFIRM {
            "INITIAL"
        } else {
            "UPDATE"
        },
        hash256_to_hex(&txid),
        height
    );
    Ok(Some(txid))
}

#[cfg(feature = "operator")]
#[derive(Clone, Debug)]
pub struct ConfirmTxBroadcastOutcome {
    pub txid: Hash256,
    pub raw: Vec<u8>,
}

/// Explicitly builds, operator-signs, benchmark-signs (via `fluxbench-cli`), validates, and
/// broadcasts a deterministic FluxNode confirmation transaction (backing the
/// `createconfirmationtransaction` RPC used by FluxOS).
#[allow(clippy::too_many_arguments)]
#[cfg(feature = "operator")]
pub fn create_and_broadcast_confirm_tx<S: KeyValueStore>(
    identity: &ActiveFluxnodeIdentity,
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    params: &ChainParams,
    flags: &ValidationFlags,
    tx_announce: &broadcast::Sender<Hash256>,
) -> Result<ConfirmTxBroadcastOutcome, String> {
    let best_block = chainstate
        .best_block()
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "chainstate has no active tip".to_string())?;
    let height = best_block.height;
    let record = chainstate
        .fluxnode_record(&identity.collateral)
        .map_err(|err| err.to_string())?
        .ok_or_else(|| {
            "configured FluxNode collateral not found in deterministic list".to_string()
        })?;

    if let Some(expected_pubkey) = chainstate
        .fluxnode_key_bytes(record.operator_pubkey)
        .map_err(|err| err.to_string())?
    {
        if expected_pubkey.as_ref() != identity.public_key_bytes.as_slice() {
            let msg = "configured fluxnodeprivkey does not match on-chain FluxNode operator pubkey";
            identity.set_last_error(msg);
            return Err(msg.to_string());
        }
    }

    let update_type = if record.status == FluxnodeStatus::Started {
        FLUXNODE_UPDATE_INITIAL_CONFIRM
    } else {
        FLUXNODE_UPDATE_CONFIRM
    };
    let sig_time = unix_now_u32();
    let op_signed = build_operator_signed_confirm_tx(
        identity,
        &record,
        update_type,
        sig_time,
        height,
        &params.consensus,
    )?;

    let bench_signed = match sign_confirm_with_fluxbench(identity, &op_signed, params) {
        Ok(tx) => tx,
        Err(err) => {
            identity.set_last_error(err.clone());
            return Err(format!(
                "Benchmark failed to sign new confirmation transaction: {err}"
            ));
        }
    };

    let raw = bench_signed
        .consensus_encode()
        .map_err(|err| format!("failed to encode benchmark-signed confirm tx: {err}"))?;
    let txid = bench_signed
        .txid()
        .map_err(|err| format!("failed to compute confirm txid: {err}"))?;

    let empty_prevouts = HashMap::new();
    let entry = mempool::build_mempool_entry(
        chainstate,
        &empty_prevouts,
        params,
        flags,
        mempool_policy,
        bench_signed,
        raw.clone(),
        false,
    )
    .map_err(|err| format!("confirm tx rejected by mempool validation: {err}"))?;

    {
        let mut guard = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        guard
            .insert(entry)
            .map_err(|err| format!("failed to insert confirm tx into mempool: {err}"))?;
    }
    let _ = tx_announce.send(txid);

    if let Ok(mut guard) = identity.runtime.lock() {
        guard.last_tried_confirm_height = height;
        guard.last_confirm_txid = Some(txid);
        guard.last_error = None;
    }
    identity.clear_last_error();
    log_info!(
        "Active FluxNode (RPC): broadcast {} confirm tx {} at height {}",
        if update_type == FLUXNODE_UPDATE_INITIAL_CONFIRM {
            "INITIAL"
        } else {
            "UPDATE"
        },
        hash256_to_hex(&txid),
        height
    );
    Ok(ConfirmTxBroadcastOutcome { txid, raw })
}

#[allow(clippy::too_many_arguments)]
pub async fn active_fluxnode_loop<S: KeyValueStore + Send + Sync + 'static>(
    identity: Arc<ActiveFluxnodeIdentity>,
    chainstate: Arc<ChainState<S>>,
    mempool: Arc<Mutex<Mempool>>,
    mempool_policy: Arc<MempoolPolicy>,
    params: Arc<ChainParams>,
    flags: ValidationFlags,
    tx_announce: broadcast::Sender<Hash256>,
    block_notify: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
) {
    let network = params.network;
    if !*shutdown.borrow() {
        let init_identity = Arc::clone(&identity);
        let _ =
            tokio::task::spawn_blocking(move || ensure_fluxbenchd_started(&init_identity, network))
                .await;
    }

    let mut ticker = tokio::time::interval(Duration::from_secs(ACTIVE_POLL_INTERVAL_SECS));
    let mut last_checked_tip: Option<Hash256> = None;
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            _ = block_notify.notified() => {}
            _ = ticker.tick() => {}
        }
        if *shutdown.borrow() {
            break;
        }
        let cs_tip = Arc::clone(&chainstate);
        let tip = match tokio::task::spawn_blocking(move || cs_tip.best_block()).await {
            Ok(Ok(Some(tip))) => tip,
            _ => continue,
        };
        if last_checked_tip == Some(tip.hash) {
            continue;
        }
        let current_height = tip.height;
        last_checked_tip = Some(tip.hash);

        let id = Arc::clone(&identity);
        let cs = Arc::clone(&chainstate);
        let mp = Arc::clone(&mempool);
        let pol = Arc::clone(&mempool_policy);
        let p = Arc::clone(&params);
        let fl = flags.clone();
        let ann = tx_announce.clone();
        match tokio::task::spawn_blocking(move || {
            try_manage_active_fluxnode(
                &id,
                cs.as_ref(),
                mp.as_ref(),
                pol.as_ref(),
                p.as_ref(),
                &fl,
                &ann,
            )
        })
        .await
        {
            Ok(Ok(Some(_))) => {}
            Ok(Ok(None)) => {}
            Ok(Err(err)) => {
                log_debug!("Active FluxNode confirm check at height {current_height}: {err}");
            }
            Err(err) => {
                log_warn!("Active FluxNode confirm task failed: {err}");
            }
        }
    }

    let stop_identity = Arc::clone(&identity);
    let _ =
        tokio::task::spawn_blocking(move || stop_managed_fluxbenchd(&stop_identity, network)).await;
}

fn unix_now_u32() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(u64::from(u32::MAX)) as u32)
        .unwrap_or(0)
}

fn parse_hash256_display_hex(hex_str: &str) -> Result<Hash256, String> {
    let bytes = hex_decode(hex_str)?;
    if bytes.len() != 32 {
        return Err(format!(
            "expected 32-byte txid hex, got {} bytes",
            bytes.len()
        ));
    }
    let mut out = [0u8; 32];
    for (i, b) in bytes.into_iter().rev().enumerate() {
        out[i] = b;
    }
    Ok(out)
}

fn hex_decode(hex_str: &str) -> Result<Vec<u8>, String> {
    let s = hex_str
        .trim()
        .strip_prefix("0x")
        .or_else(|| hex_str.trim().strip_prefix("0X"))
        .unwrap_or_else(|| hex_str.trim());
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit".to_string())?;
        let lo = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "invalid hex digit".to_string())?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::params::consensus_params;
    use fluxd_fluxnode::storage::KeyId;
    use fluxd_primitives::secret_key_to_wif;

    #[test]
    fn active_identity_validates_wif_and_signs_confirm_and_pon_hash() {
        let secret = [0x42u8; 32];
        let wif = secret_key_to_wif(&secret, Network::Mainnet, true);
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(Zeroizing::new(wif)),
            outpoint_hash: Some(
                "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20".to_string(),
            ),
            outpoint_index: Some(1),
            arcane: false,
            pon_minter: true,
            ..Default::default()
        };
        let identity =
            ActiveFluxnodeIdentity::from_config(&cfg, Network::Mainnet).expect("identity");
        assert_eq!(identity.public_key_bytes.len(), 33);
        assert_eq!(identity.collateral.index, 1);
        assert_eq!(identity.collateral.hash[0], 0x20);
        assert_eq!(identity.collateral.hash[31], 0x01);

        let record = FluxnodeRecord {
            collateral: identity.collateral.clone(),
            status: FluxnodeStatus::Started,
            tier: 1,
            start_height: 2_100_000,
            confirmed_height: 0,
            last_confirmed_height: 0,
            last_paid_height: 0,
            collateral_value: 1_000 * fluxd_consensus::money::COIN,
            operator_pubkey: KeyId([0u8; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        let consensus = consensus_params(Network::Mainnet);
        assert_eq!(
            needed_confirm_update_type(&record, 2_100_005, &consensus),
            Some(FLUXNODE_UPDATE_INITIAL_CONFIRM)
        );

        let tx = build_operator_signed_confirm_tx(
            &identity,
            &record,
            FLUXNODE_UPDATE_INITIAL_CONFIRM,
            1_750_000_000,
            2_100_005,
            &consensus,
        )
        .expect("build confirm tx");
        assert_eq!(tx.version, FLUXNODE_TX_UPGRADEABLE_VERSION);
        let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(confirm))) = &tx.fluxnode else {
            panic!("expected v6 confirm tx");
        };
        let msg = confirm_operator_message(confirm);
        verify_signed_message(&identity.public_key_bytes, &confirm.sig, &msg)
            .expect("operator signature must verify");

        // PON block hash ECDSA signature must verify cleanly.
        let block_hash = [0xabu8; 32];
        let der_sig = identity
            .sign_pon_block_hash(&block_hash)
            .expect("sign pon hash");
        let secp = Secp256k1::verification_only();
        let pk = PublicKey::from_slice(&identity.public_key_bytes).expect("pk");
        let parsed = secp256k1::ecdsa::Signature::from_der(&der_sig).expect("der");
        secp.verify_ecdsa(&Message::from_digest(block_hash), &parsed, &pk)
            .expect("pon sig verify");
    }

    #[test]
    fn confirm_update_interval_tracks_halving_and_pon_upgrades() {
        let consensus = consensus_params(Network::Mainnet);
        let mut record = FluxnodeRecord {
            collateral: OutPoint {
                hash: [1u8; 32],
                index: 0,
            },
            status: FluxnodeStatus::Confirmed,
            tier: 1,
            start_height: 2_100_000,
            confirmed_height: 2_100_010,
            last_confirmed_height: 2_100_010,
            last_paid_height: 0,
            collateral_value: 1_000 * fluxd_consensus::money::COIN,
            operator_pubkey: KeyId([0u8; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: "1.2.3.4:16125".to_string(),
            ip_raw: None,
        };
        // Below V3 update interval under PON: no confirm needed yet.
        assert_eq!(
            needed_confirm_update_type(
                &record,
                2_100_010 + FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V3,
                &consensus
            ),
            None
        );
        // Strictly above V3 update interval under PON: UPDATE_CONFIRM required.
        assert_eq!(
            needed_confirm_update_type(
                &record,
                2_100_010 + FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V3 + 1,
                &consensus
            ),
            Some(FLUXNODE_UPDATE_CONFIRM)
        );
        // DoS protection nodes must not emit confirm txs.
        record.status = FluxnodeStatus::DosProtection;
        assert_eq!(
            needed_confirm_update_type(
                &record,
                2_100_010 + FLUXNODE_CONFIRM_UPDATE_MIN_HEIGHT_V3 + 100,
                &consensus
            ),
            None
        );
    }

    #[test]
    fn parse_benchmark_sign_response_handles_complete_and_pending_status() {
        let pending = r#"{"status":"running"}"#;
        assert!(parse_benchmark_sign_response(pending).is_err());

        let tx = Transaction {
            f_overwintered: false,
            version: 1,
            version_group_id: 0,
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
        };
        let hex = hex_encode(&tx.consensus_encode().expect("encode"));
        let ok_json = format!(r#"{{"status":"complete","tier":"CUMULUS","hex":"{hex}"}}"#);
        let decoded = parse_benchmark_sign_output(&BenchCliOutput {
            stdout: ok_json,
            stderr: String::new(),
        })
        .expect("decode complete JSON signed tx");
        assert_eq!(decoded.version, 1);

        let hex_only_json = format!(r#"{{"hex":"  {hex}\n"}}"#);
        let decoded_hex_only = parse_benchmark_sign_output(&BenchCliOutput {
            stdout: hex_only_json,
            stderr: String::new(),
        })
        .expect("decode hex-only JSON signed tx");
        assert_eq!(decoded_hex_only.version, 1);

        let quoted_hex_json = format!(r#""{hex}""#);
        let decoded_quoted = parse_benchmark_sign_output(&BenchCliOutput {
            stdout: quoted_hex_json,
            stderr: String::new(),
        })
        .expect("decode JSON string hex signed tx");
        assert_eq!(decoded_quoted.version, 1);

        // Bare hex string output matching C++ `fluxd` (`src/fluxnode/benchmarks.cpp:269`),
        // with surrounding whitespace and uppercase hex digits.
        let bare_hex_output = BenchCliOutput {
            stdout: format!("  \n{}\r\n  ", hex.to_ascii_uppercase()),
            stderr: String::new(),
        };
        let decoded_bare =
            parse_benchmark_sign_output(&bare_hex_output).expect("decode bare hex signed tx");
        assert_eq!(decoded_bare.version, 1);

        // Reject odd-length bare hex and empty output cleanly.
        assert!(parse_benchmark_sign_output(&BenchCliOutput {
            stdout: format!("{hex}0"),
            stderr: String::new(),
        })
        .is_err());
        assert!(parse_benchmark_sign_output(&BenchCliOutput {
            stdout: "   \n ".to_string(),
            stderr: String::new(),
        })
        .is_err());

        let err = parse_benchmark_sign_output(&BenchCliOutput {
            stdout: "not-json".to_string(),
            stderr: "bench rpc socket refused".to_string(),
        })
        .expect_err("invalid stdout json/hex should fail");
        assert!(
            err.contains("bench rpc socket refused"),
            "stderr diagnostic missing from parse error: {err}"
        );
    }

    #[test]
    fn bench_network_arg_matches_expected_cli_flags() {
        assert_eq!(bench_network_arg(Network::Mainnet), None);
        assert_eq!(bench_network_arg(Network::Testnet), Some("-testnet"));
        assert_eq!(bench_network_arg(Network::Regtest), Some("-regtest"));
    }

    #[test]
    fn verify_benchmark_signed_confirm_tx_accepts_valid_bench_fields_and_rejects_tampering() {
        let secret = [0x42u8; 32];
        let wif = secret_key_to_wif(&secret, Network::Mainnet, true);
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(Zeroizing::new(wif)),
            outpoint_hash: Some(
                "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20".to_string(),
            ),
            outpoint_index: Some(1),
            arcane: false,
            pon_minter: false,
            ..Default::default()
        };
        let identity =
            ActiveFluxnodeIdentity::from_config(&cfg, Network::Mainnet).expect("identity");
        let record = FluxnodeRecord {
            collateral: identity.collateral.clone(),
            status: FluxnodeStatus::Started,
            tier: 1,
            start_height: 2_100_000,
            confirmed_height: 0,
            last_confirmed_height: 0,
            last_paid_height: 0,
            collateral_value: 1_000 * fluxd_consensus::money::COIN,
            operator_pubkey: KeyId([0u8; 32]),
            collateral_pubkey: None,
            p2sh_script: None,
            delegates: None,
            ip: String::new(),
            ip_raw: None,
        };
        let consensus = consensus_params(Network::Mainnet);
        let expected = build_operator_signed_confirm_tx(
            &identity,
            &record,
            FLUXNODE_UPDATE_INITIAL_CONFIRM,
            1_750_000_000,
            2_100_005,
            &consensus,
        )
        .expect("build confirm tx");

        // Valid benchmark response populates only benchmark_tier, benchmark_sig_time, ip, benchmark_sig.
        let mut valid_signed = expected.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = valid_signed.fluxnode.as_mut() {
            c.benchmark_tier = 1;
            c.benchmark_sig_time = 1_750_000_005;
            c.ip = "203.0.113.42:16125".to_string();
            c.benchmark_sig = vec![0xaa; 65];
        }
        verify_benchmark_signed_confirm_tx(&expected, &valid_signed, &identity.public_key_bytes)
            .expect("valid benchmark-signed confirm tx must pass");

        // 1. Tampered collateral outpoint hash
        let mut tampered = valid_signed.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = tampered.fluxnode.as_mut() {
            c.collateral.hash[0] ^= 0xff;
        }
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 2. Tampered collateral outpoint index
        let mut tampered = valid_signed.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = tampered.fluxnode.as_mut() {
            c.collateral.index = 99;
        }
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 3. Tampered update_type
        let mut tampered = valid_signed.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = tampered.fluxnode.as_mut() {
            c.update_type = FLUXNODE_UPDATE_CONFIRM;
        }
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 4. Tampered sig_time
        let mut tampered = valid_signed.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = tampered.fluxnode.as_mut() {
            c.sig_time += 1;
        }
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 5. Tampered operator signature
        let mut tampered = valid_signed.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = tampered.fluxnode.as_mut() {
            c.sig[10] ^= 0x01;
        }
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 6. Downgraded tx version / fluxnode payload variant (V6 -> V5)
        let mut tampered = valid_signed.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = valid_signed.fluxnode.clone() {
            tampered.version = FLUXNODE_TX_VERSION;
            tampered.fluxnode = Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(c)));
        }
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 7. Swapped fluxnode payload from Confirm -> Start (e.g. injecting pubkey/collateral_pubkey)
        let mut tampered = valid_signed.clone();
        tampered.fluxnode = Some(FluxnodeTx::V6(FluxnodeTxV6::Start(
            fluxd_primitives::transaction::FluxnodeStartV6 {
                flux_tx_version: fluxd_primitives::transaction::FLUXNODE_INTERNAL_NORMAL_TX_VERSION,
                variant: fluxd_primitives::transaction::FluxnodeStartVariantV6::Normal {
                    collateral: identity.collateral.clone(),
                    collateral_pubkey: identity.public_key_bytes.clone(),
                    pubkey: identity.public_key_bytes.clone(),
                    sig_time: 1_750_000_000,
                    sig: vec![0x11; 65],
                },
                using_delegates: false,
                delegates: None,
            },
        )));
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 8. Injected output on outer transaction
        let mut tampered = valid_signed.clone();
        tampered.vout.push(fluxd_primitives::transaction::TxOut {
            value: 1,
            script_pubkey: vec![0x51],
        });
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &tampered,
            &identity.public_key_bytes
        )
        .is_err());

        // 9. Wrong operator public key
        let other_secret = [0x43u8; 32];
        let other_wif = secret_key_to_wif(&other_secret, Network::Mainnet, true);
        let other_cfg = ActiveFluxnodeConfig {
            privkey_wif: Some(Zeroizing::new(other_wif)),
            ..cfg
        };
        let other_identity =
            ActiveFluxnodeIdentity::from_config(&other_cfg, Network::Mainnet).expect("other id");
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &valid_signed,
            &other_identity.public_key_bytes
        )
        .is_err());

        // 10. Missing benchmark signature must be rejected before mempool submission
        let mut missing_bench_sig = valid_signed.clone();
        if let Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) = missing_bench_sig.fluxnode.as_mut()
        {
            c.benchmark_sig.clear();
        }
        assert!(verify_benchmark_signed_confirm_tx(
            &expected,
            &missing_bench_sig,
            &identity.public_key_bytes
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn run_command_capture_drains_large_stderr_without_deadlock_and_reports_stderr() {
        // Write >100 KiB to stderr (exceeding Linux 64 KiB pipe buffer) AND valid stdout concurrently.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "head -c 102400 /dev/zero | tr '\\0' 'e' >&2; printf '{\"status\":\"online\"}'",
        ]);
        let out = run_command_capture(&mut cmd, Duration::from_secs(5), MAX_BENCH_CLI_OUTPUT_BYTES)
            .expect("concurrent stdout+stderr drain must not deadlock");
        assert_eq!(out.stdout, r#"{"status":"online"}"#);
        assert_eq!(out.stderr.len(), 102400);

        // Non-zero exit includes stderr text in error diagnostics.
        let mut fail_cmd = Command::new("/bin/sh");
        fail_cmd.args(["-c", "echo 'rpc connection refused' >&2; exit 2"]);
        let err = run_command_capture(
            &mut fail_cmd,
            Duration::from_secs(5),
            MAX_BENCH_CLI_OUTPUT_BYTES,
        )
        .expect_err("non-zero exit must fail");
        assert!(
            err.contains("rpc connection refused"),
            "stderr missing from error diagnostic: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stop_managed_child_terminates_and_reaps_process() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        stop_managed_child_with_graceful(&mut child, Duration::from_millis(50), || false);
        // Process must already be reaped (try_wait returns Ok(Some(_)) or ECHILD).
        assert!(
            !matches!(child.try_wait(), Ok(None)),
            "managed child must be terminated and reaped on shutdown"
        );
    }

    #[test]
    fn active_fluxnode_config_redacts_wif_in_debug_and_clears_secret() {
        let secret_wif = "5HueCGU8rMjxEXxiPuD5BDku4MkFqeZyd4dZ1jvhTVqvbTLvyTJ";
        let mut cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(Zeroizing::new(secret_wif.to_string())),
            outpoint_hash: Some("aa".repeat(32)),
            outpoint_index: Some(0),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains(secret_wif),
            "Debug output must never leak plaintext privkey_wif"
        );
        assert!(dbg.contains("<redacted>"));

        cfg.clear_secret();
        assert!(cfg.privkey_wif.is_none());
    }

    #[test]
    fn bench_binary_lookup_skips_relative_path_entries_and_tor_blocks_autostart() {
        let dir =
            std::env::temp_dir().join(format!("fluxd-bench-path-hardening-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let abs_dir = dir.join("abs_bin");
        std::fs::create_dir_all(&abs_dir).expect("mkdir");
        let bin_path = abs_dir.join("fluxbench-cli");
        std::fs::write(&bin_path, "#!/bin/sh\nexit 0\n").expect("write bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&bin_path).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&bin_path, perms).expect("chmod");
        }

        // Relative PATH entries ("", ".", "./bin") must be skipped.
        let rel_path = std::ffi::OsStr::new(":.:./bin:relative/dir");
        assert!(
            find_bench_binary_in(None, None, Some(rel_path), &["fluxbench-cli"]).is_none(),
            "relative and empty PATH entries must never resolve binaries"
        );

        // Absolute PATH entry resolves cleanly.
        let mixed_path = format!(":.:{}", abs_dir.display());
        let found = find_bench_binary_in(
            None,
            None,
            Some(std::ffi::OsStr::new(&mixed_path)),
            &["fluxbench-cli"],
        );
        assert_eq!(found.as_deref(), Some(bin_path.as_path()));

        // Explicit binary path validation refuses relative paths and accepts absolute paths.
        assert!(
            validate_configured_binary_path(Some(Path::new("./fluxbenchd")), "fluxbenchdpath")
                .is_err()
        );
        assert_eq!(
            validate_configured_binary_path(Some(&bin_path), "fluxbenchclipath")
                .expect("abs path ok"),
            Some(bin_path.clone())
        );

        // Privacy mode (--tor/--proxy) refuses auto-launching fluxbenchd.
        let secret = [0x42u8; 32];
        let wif = secret_key_to_wif(&secret, Network::Mainnet, true);
        let cfg = ActiveFluxnodeConfig {
            enabled: true,
            privkey_wif: Some(Zeroizing::new(wif)),
            outpoint_hash: Some("11".repeat(32)),
            outpoint_index: Some(0),
            fluxbench_daemon_path: Some(bin_path),
            ..Default::default()
        };
        let identity =
            ActiveFluxnodeIdentity::from_config(&cfg, Network::Mainnet).expect("identity");
        let started = ensure_fluxbenchd_started_with_proxy_flag(&identity, Network::Mainnet, true);
        assert!(
            !started,
            "privacy mode must refuse auto-launching fluxbenchd"
        );
        let last_err = identity
            .runtime_snapshot()
            .last_error
            .expect("refusal must record diagnostic");
        assert!(
            last_err.contains("--tor/--proxy"),
            "unexpected privacy auto-launch error: {last_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
