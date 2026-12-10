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
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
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
use fluxd_consensus::{fluxnode_tier_from_collateral, Hash256};
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus};
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::transaction::{
    FluxnodeConfirmTx, FluxnodeTx, FluxnodeTxV5, FluxnodeTxV6, Transaction,
    FLUXNODE_TX_UPGRADEABLE_VERSION, FLUXNODE_TX_VERSION,
};
use fluxd_primitives::wif_to_secret_key;
use fluxd_script::message::{signed_message_hash, verify_signed_message};
use fluxd_storage::KeyValueStore;
use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};
use serde_json::Value;
use tokio::sync::{broadcast, watch, Notify};
use zeroize::Zeroize;

use crate::mempool::{self, Mempool, MempoolPolicy};
use crate::stats::hash256_to_hex;

pub const FLUXNODE_UPDATE_INITIAL_CONFIRM: u8 = 0;
pub const FLUXNODE_UPDATE_CONFIRM: u8 = 1;

const BENCH_CLI_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BENCH_CLI_OUTPUT_BYTES: usize = 256 * 1024;
const ACTIVE_POLL_INTERVAL_SECS: u64 = 5;
const INITIAL_CONFIRM_RETRY_BLOCKS: i32 = 3;

/// Configuration parsed from `flux.conf` / CLI (`fluxnode*` or legacy `zelnode*` keys).
#[derive(Clone, Debug, Default)]
pub struct ActiveFluxnodeConfig {
    pub enabled: bool,
    pub privkey_wif: Option<String>,
    pub outpoint_hash: Option<String>,
    pub outpoint_index: Option<u32>,
    pub arcane: bool,
    pub pon_minter: bool,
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
    pon_minter_running: AtomicBool,
    pon_blocks_minted: AtomicU64,
    runtime: Mutex<ActiveFluxnodeRuntimeStatus>,
}

impl Drop for ActiveFluxnodeIdentity {
    fn drop(&mut self) {
        self.secret_bytes.zeroize();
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
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "You must specify a fluxnodeprivkey in the configuration.".to_string()
            })?;
        let (secret_bytes, compressed) = wif_to_secret_key(wif, network).map_err(|_| {
            "Invalid fluxnodeprivkey. Please check WIF format and network.".to_string()
        })?;
        let secret = SecretKey::from_slice(&secret_bytes)
            .map_err(|_| "Invalid fluxnodeprivkey scalar.".to_string())?;
        let secp = Secp256k1::new();
        let pubkey = PublicKey::from_secret_key(&secp, &secret);
        let public_key_bytes = if compressed {
            pubkey.serialize().to_vec()
        } else {
            pubkey.serialize_uncompressed().to_vec()
        };

        Ok(Self {
            secret_bytes,
            compressed,
            public_key_bytes,
            collateral,
            arcane: cfg.arcane,
            pon_minter_enabled: cfg.pon_minter,
            pon_minter_running: AtomicBool::new(false),
            pon_blocks_minted: AtomicU64::new(0),
            runtime: Mutex::new(ActiveFluxnodeRuntimeStatus {
                last_tried_confirm_height: -100,
                ..Default::default()
            }),
        })
    }

    pub fn secret_key(&self) -> Result<SecretKey, String> {
        SecretKey::from_slice(&self.secret_bytes)
            .map_err(|_| "active fluxnode secret key invalid".to_string())
    }

    /// Signs a 32-byte PON block header hash with low-S normalized DER ECDSA,
    /// matching C++ `CKey::Sign(blockHash, block.vchBlockSig)`.
    pub fn sign_pon_block_hash(&self, block_hash: &Hash256) -> Result<Vec<u8>, String> {
        let secp = Secp256k1::signing_only();
        let secret = self.secret_key()?;
        let msg = Message::from_digest(*block_hash);
        let mut sig = secp.sign_ecdsa(&msg, &secret);
        sig.normalize_s();
        Ok(sig.serialize_der().to_vec())
    }

    /// Signs a FluxNode operator message using compact recoverable ECDSA,
    /// matching C++ `CObfuScationSigner::SignMessage` / `verify_signed_message`.
    pub fn sign_fluxnode_message(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        let secp = Secp256k1::new();
        let secret = self.secret_key()?;
        let digest = signed_message_hash(message);
        let msg = Message::from_digest(digest);
        let rec_sig = secp.sign_ecdsa_recoverable(&msg, &secret);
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

    pub fn is_pon_minter_running(&self) -> bool {
        self.pon_minter_running.load(Ordering::Acquire)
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
    mempool
        .entries()
        .any(|entry| match entry.tx.fluxnode.as_ref() {
            Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(c)))
            | Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) => &c.collateral == collateral,
            Some(FluxnodeTx::V5(FluxnodeTxV5::Start(s))) => &s.collateral == collateral,
            Some(FluxnodeTx::V6(FluxnodeTxV6::Start(s))) => match &s.variant {
                fluxd_primitives::transaction::FluxnodeStartVariantV6::Normal {
                    collateral: c,
                    ..
                }
                | fluxd_primitives::transaction::FluxnodeStartVariantV6::P2sh {
                    collateral: c,
                    ..
                } => c == collateral,
            },
            None => false,
        })
}

fn find_bench_binary(names: &[&str]) -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn bench_network_arg(network: Network) -> Option<&'static str> {
    match network {
        Network::Testnet => Some("-testnet"),
        Network::Regtest => Some("-regtest"),
        Network::Mainnet => None,
    }
}

fn run_bench_cli(network: Network, args: &[&str]) -> Result<String, String> {
    let cli = find_bench_binary(&["fluxbench-cli", "zelbench-cli"])
        .ok_or_else(|| "fluxbench-cli not found".to_string())?;
    let mut cmd = Command::new(cli);
    if let Some(arg) = bench_network_arg(network) {
        cmd.arg(arg);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn fluxbench-cli: {err}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "fluxbench-cli stdout unavailable".to_string())?;

    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = (&mut stdout).take((MAX_BENCH_CLI_OUTPUT_BYTES + 1) as u64);
        let _ = limited.read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + BENCH_CLI_TIMEOUT;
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
    let buf = reader
        .join()
        .map_err(|_| "fluxbench-cli reader thread panicked".to_string())?;
    if buf.len() > MAX_BENCH_CLI_OUTPUT_BYTES {
        return Err("fluxbench-cli output exceeded safety cap".to_string());
    }
    let text = String::from_utf8_lossy(&buf).trim().to_string();
    if !status.success() {
        return Err(format!("fluxbench-cli exited with {status}: {text}"));
    }
    Ok(text)
}

pub fn is_fluxbenchd_online(network: Network) -> bool {
    let Ok(output) = run_bench_cli(network, &["getstatus", "true"]) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&output) else {
        return false;
    };
    matches!(value.get("status").and_then(Value::as_str), Some("online"))
}

/// Ensures `fluxbenchd` is running when starting in `fluxnode=1` mode (skipped on ArcaneOS
/// where systemd manages `fluxbenchd`, and skipped on regtest).
pub fn ensure_fluxbenchd_started(identity: &ActiveFluxnodeIdentity, network: Network) {
    if identity.arcane || network == Network::Regtest {
        return;
    }
    if is_fluxbenchd_online(network) {
        log_info!("Active FluxNode: fluxbenchd is online");
        return;
    }
    let Some(daemon) = find_bench_binary(&["fluxbenchd", "zelbenchd"]) else {
        log_warn!(
            "Active FluxNode: fluxbenchd binary not found in executable directory or PATH; auto-confirm will retry once fluxbenchd is started"
        );
        return;
    };
    let mut cmd = Command::new(&daemon);
    if let Some(arg) = bench_network_arg(network) {
        cmd.arg(arg);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(_) => {
            log_info!("Active FluxNode: launched {}", daemon.display());
            std::thread::sleep(Duration::from_secs(4));
            if is_fluxbenchd_online(network) {
                log_info!("Active FluxNode: fluxbenchd came online");
            } else {
                log_warn!("Active FluxNode: fluxbenchd is still initializing");
            }
        }
        Err(err) => {
            log_warn!(
                "Active FluxNode: failed to start {}: {err}",
                daemon.display()
            );
        }
    }
}

/// Parses the JSON response returned by `fluxbench-cli signfluxnodetransaction <hex>`.
pub fn parse_benchmark_sign_response(response: &str) -> Result<Transaction, String> {
    let value: Value = serde_json::from_str(response)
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
    let bytes = hex_decode(hex_str)?;
    Transaction::consensus_decode(&bytes)
        .map_err(|err| format!("failed to decode benchmark-signed transaction: {err}"))
}

fn sign_confirm_with_fluxbench(
    tx: &Transaction,
    record: &FluxnodeRecord,
    height: i32,
    params: &ChainParams,
) -> Result<Transaction, String> {
    if params.network == Network::Regtest {
        // Regtest local bypass matching C++ `IsTestnetBenchmarkBypassActive()`.
        let mut out = tx.clone();
        let tier = fluxnode_tier_from_collateral(height, record.collateral_value, &params.fluxnode)
            .unwrap_or(1);
        let now = unix_now_u32();
        match out.fluxnode.as_mut() {
            Some(FluxnodeTx::V5(FluxnodeTxV5::Confirm(c)))
            | Some(FluxnodeTx::V6(FluxnodeTxV6::Confirm(c))) => {
                c.benchmark_tier = tier;
                c.benchmark_sig_time = now;
            }
            _ => return Err("expected confirm fluxnode transaction".to_string()),
        }
        return Ok(out);
    }

    if !is_fluxbenchd_online(params.network) {
        return Err("fluxbenchd is not running".to_string());
    }
    let raw = tx
        .consensus_encode()
        .map_err(|err| format!("failed to encode confirm tx: {err}"))?;
    let hex_str = hex_encode(&raw);
    let output = run_bench_cli(params.network, &["signfluxnodetransaction", &hex_str])?;
    parse_benchmark_sign_response(&output)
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
    if best_header_height.saturating_sub(best_block.height) > 2 {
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

    // Rate-limit retries to once every 4 blocks (C++ activefluxnode.cpp:45).
    let last_tried = identity.runtime_snapshot().last_tried_confirm_height;
    if height.saturating_sub(last_tried) <= INITIAL_CONFIRM_RETRY_BLOCKS {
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

    let bench_signed = match sign_confirm_with_fluxbench(&op_signed, &record, height, params) {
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

#[derive(Clone, Debug)]
pub struct ConfirmTxBroadcastOutcome {
    pub txid: Hash256,
    pub raw: Vec<u8>,
}

/// Explicitly builds, operator-signs, benchmark-signs (via `fluxbench-cli`), validates, and
/// broadcasts a deterministic FluxNode confirmation transaction (backing the
/// `createconfirmationtransaction` RPC used by FluxOS).
#[allow(clippy::too_many_arguments)]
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

    let bench_signed = match sign_confirm_with_fluxbench(&op_signed, &record, height, params) {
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
    let init_identity = Arc::clone(&identity);
    let _ = tokio::task::spawn_blocking(move || ensure_fluxbenchd_started(&init_identity, network))
        .await;

    let mut ticker = tokio::time::interval(Duration::from_secs(ACTIVE_POLL_INTERVAL_SECS));
    let mut last_checked_height: i32 = -1;
    loop {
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
        let current_height = match chainstate.best_block() {
            Ok(Some(tip)) => tip.height,
            _ => continue,
        };
        if current_height == last_checked_height {
            continue;
        }
        last_checked_height = current_height;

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
            privkey_wif: Some(wif),
            outpoint_hash: Some(
                "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20".to_string(),
            ),
            outpoint_index: Some(1),
            arcane: false,
            pon_minter: true,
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
        let decoded = parse_benchmark_sign_response(&ok_json).expect("decode signed tx");
        assert_eq!(decoded.version, 1);
    }
}
