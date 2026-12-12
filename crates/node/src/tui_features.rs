//! Modular TUI feature helpers bridging Flux next-gen node capabilities into the terminal UI:
//! - Time-Locked Vaults (Inheritance & Clawback) status, countdowns, and live mempool alarms
//! - Lock-free Consensus VM Transaction Dry-Run Simulator (`simulatetransaction`)
//! - Safe loopback Local PoN Explorer URL resolution and redacted Tor v3 `.onion` display

use std::path::Path;
use std::sync::Mutex;

use fluxd_chainstate::state::ChainState;
use fluxd_consensus::params::ChainParams;
use fluxd_storage::KeyValueStore;

use crate::mempool::{Mempool, MempoolPolicy};
use crate::pq_timelock::{
    expired_vault_warning, is_timelock_expired, scan_mempool_snapshot_for_vault_alerts,
    snapshot_mempool_for_vault_alerts, LocktimeKind, PqTimelockVaultKind, PqTimelockVaultRecord,
    PqTimelockVaultStore, PqVaultSpendAlert, TimelockSpendBranch,
};
use crate::tx_sim::{
    decode_sim_transaction, simulate_decoded_transaction_with_options, SimMempoolSnapshot,
    SimOptions, SimulationReport,
};
use crate::wallet::Wallet;

/// One display row in the TUI Time-Locked Vaults view.
#[derive(Clone, Debug)]
pub(crate) struct TimelockVaultRow {
    pub kind: PqTimelockVaultKind,
    pub address: String,
    pub label: Option<String>,
    pub locktime: u32,
    pub locktime_kind: LocktimeKind,
    pub countdown_label: String,
    pub expired: bool,
    pub expired_warning: Option<String>,
    pub archived: bool,
    pub spent_txid: Option<String>,
    pub spent_branch: Option<TimelockSpendBranch>,
    pub preimage_exposed: bool,
    pub pending_spend: bool,
    pub verification_pending: bool,
    pub active_alert: Option<PqVaultSpendAlert>,
    pub redeem_script_len: usize,
}

/// Snapshot of all locally tracked Time-Locked Vaults and live mempool alarms.
#[derive(Clone, Debug, Default)]
pub(crate) struct TimelockSnapshot {
    pub rows: Vec<TimelockVaultRow>,
    pub alerts: Vec<PqVaultSpendAlert>,
    pub expired_count: usize,
    pub error: Option<String>,
}

/// Formats a human-readable countdown for a BIP 65 block-height or Unix-timestamp locktime.
pub(crate) fn format_locktime_countdown(
    locktime: u32,
    kind: LocktimeKind,
    tip_height: i32,
    now_unix: u64,
) -> String {
    match kind {
        LocktimeKind::BlockHeight => {
            let target = i64::from(locktime);
            let cur = i64::from(tip_height.max(0));
            if cur >= target {
                format!("unlocked (#{locktime})")
            } else {
                let rem = target - cur;
                let est_secs = rem.saturating_mul(30);
                format!("{rem} blk (~{})", format_short_duration(est_secs as u64))
            }
        }
        LocktimeKind::UnixTimestamp => {
            let target = u64::from(locktime);
            if now_unix >= target {
                format!("unlocked (t={locktime})")
            } else {
                format!("in {}", format_short_duration(target - now_unix))
            }
        }
    }
}

fn format_short_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// Reconcile before displaying a confirmed spend. Never hold a vault or
/// wallet lock across the mempool snapshot, or the mempool lock across a write.
pub(crate) fn load_timelock_snapshot<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    tip_height: i32,
    now_unix: u64,
) -> TimelockSnapshot {
    try_timelock_snapshot(chainstate, mempool, wallet, tip_height, now_unix).unwrap_or_else(
        |error| TimelockSnapshot {
            error: Some(error),
            ..TimelockSnapshot::default()
        },
    )
}

fn try_timelock_snapshot<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    tip_height: i32,
    now_unix: u64,
) -> Result<TimelockSnapshot, String> {
    let (data_dir, network) = {
        let guard = wallet.lock().map_err(|_| "wallet lock poisoned")?;
        (guard.data_dir(), guard.network())
    };
    crate::rpc::reconcile_pq_timelock_pending_spends(chainstate, mempool, wallet, network)?;
    let store = {
        let _guard = crate::pq_vault::pq_vault_lock()
            .lock()
            .map_err(|_| "pq vault lock poisoned")?;
        let Some(store) = PqTimelockVaultStore::load(&data_dir)? else {
            return Ok(TimelockSnapshot::default());
        };
        store
    };
    let snapshot = {
        let mp = mempool.lock().map_err(|_| "mempool lock poisoned")?;
        snapshot_mempool_for_vault_alerts(&mp)
    };
    let alerts = scan_mempool_snapshot_for_vault_alerts(&store.vaults, &snapshot, |_| None);
    crate::rpc::remember_vault_alerts(wallet, &alerts)
        .map_err(|err| format!("Vault alarm detected. Failed to save disclosure. {err}"))?;

    let tip_u32 = u32::try_from(tip_height.max(0)).unwrap_or(0);
    let mut rows = Vec::with_capacity(store.vaults.len());
    let mut expired_count = 0usize;
    for vault in &store.vaults {
        let expired = is_timelock_expired(vault.locktime, vault.locktime_kind, tip_u32, now_unix);
        if expired && !vault.archived && vault.spent_txid.is_none() {
            expired_count += 1;
        }
        let warning = expired_vault_warning(vault, tip_u32, now_unix);
        let active_alert = alerts
            .iter()
            .find(|alert| alert.vault_address == vault.address)
            .cloned();
        rows.push(build_timelock_row(
            vault,
            tip_height,
            now_unix,
            expired,
            warning,
            active_alert,
            store.spends.get(&vault.address),
        ));
    }

    Ok(TimelockSnapshot {
        rows,
        alerts,
        expired_count,
        error: None,
    })
}

fn build_timelock_row(
    vault: &PqTimelockVaultRecord,
    tip_height: i32,
    now_unix: u64,
    expired: bool,
    expired_warning: Option<String>,
    active_alert: Option<PqVaultSpendAlert>,
    tracking: Option<&crate::pq_vault::VaultSpend>,
) -> TimelockVaultRow {
    TimelockVaultRow {
        kind: vault.kind,
        address: vault.address.clone(),
        label: vault.label.clone(),
        locktime: vault.locktime,
        locktime_kind: vault.locktime_kind,
        countdown_label: format_locktime_countdown(
            vault.locktime,
            vault.locktime_kind,
            tip_height,
            now_unix,
        ),
        expired,
        expired_warning,
        archived: vault.archived,
        spent_txid: vault.spent_txid.clone(),
        spent_branch: vault.spent_branch,
        preimage_exposed: active_alert.is_some() || tracking.is_some_and(|s| s.preimage_exposed),
        pending_spend: vault.pending_spend_txid.is_some(),
        verification_pending: tracking.is_some_and(|s| s.verification_hint.is_some()),
        active_alert,
        redeem_script_len: vault.redeem_script_hex.len() / 2,
    }
}

/// Safe operator CLI guidance for spending a timelock vault without ever placing secrets in argv.
pub(crate) fn safe_timelock_spend_hint(row: &TimelockVaultRow) -> String {
    let branch = match row.kind {
        PqTimelockVaultKind::Inheritance => "owner|heir",
        PqTimelockVaultKind::Clawback => "emergency|hot",
    };
    format!(
        "fluxd-rust pq timelock-spend <vault> <{branch}> <dest> --privkey-file <k> --preimage-file <p> --redeem-script @<kit>"
    )
}

/// Compact structured result shown inside the TUI Consensus VM Dry-Run Simulator modal.
#[derive(Clone, Debug)]
pub(crate) struct TxSimInputRow {
    pub index: usize,
    pub script_type: String,
    pub value_zat: Option<i64>,
    pub vm_status: String,
    pub vm_error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct TxSimSummary {
    pub verdict: String,
    pub standard_valid: bool,
    pub consensus_valid: bool,
    pub txid: String,
    pub size_bytes: usize,
    pub fee_zat: Option<i64>,
    pub fee_rate_sat_per_byte: Option<f64>,
    pub sigops: u32,
    pub max_standard_sigops: u32,
    pub locktime_ready: bool,
    pub inputs: Vec<TxSimInputRow>,
    pub warnings: Vec<String>,
    pub rejections: Vec<String>,
}

impl From<SimulationReport> for TxSimSummary {
    fn from(report: SimulationReport) -> Self {
        Self {
            verdict: report.verdict,
            standard_valid: report.standard_valid,
            consensus_valid: report.consensus_valid,
            txid: report.txid,
            size_bytes: report.size_bytes,
            fee_zat: report.fee_zat,
            fee_rate_sat_per_byte: report.fee_rate_sat_per_byte,
            sigops: report.sigops,
            max_standard_sigops: report.max_standard_sigops,
            locktime_ready: report.locktime_ready,
            inputs: report
                .inputs
                .into_iter()
                .map(|inp| TxSimInputRow {
                    index: inp.index,
                    script_type: inp.script_type.as_str().to_string(),
                    value_zat: inp.value_zat,
                    vm_status: inp.vm_status,
                    vm_error: inp.vm_error,
                })
                .collect(),
            warnings: report.warnings,
            rejections: report.rejections,
        }
    }
}

/// Runs a 100% read-only Consensus VM dry-run on `raw_tx_hex` without mutating chainstate or
/// broadcasting, releasing the mempool mutex before storage and script VM execution.
pub(crate) fn run_tx_dry_run_hex<S: KeyValueStore>(
    raw_tx_hex: &str,
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    chain_params: &ChainParams,
    policy: &MempoolPolicy,
) -> Result<TxSimSummary, String> {
    let trimmed = raw_tx_hex.trim();
    if trimmed.is_empty() {
        return Err("Paste a raw transaction hex string to simulate.".to_string());
    }
    let (tx, txid, size_bytes) = decode_sim_transaction(trimmed).map_err(|err| err.to_string())?;
    let snapshot = {
        let mp = mempool
            .lock()
            .map_err(|_| "mempool lock poisoned".to_string())?;
        SimMempoolSnapshot::from_mempool(&mp, &tx, &txid)
    };
    let report = simulate_decoded_transaction_with_options(
        &tx,
        txid,
        size_bytes,
        chainstate,
        Some(&snapshot),
        chain_params,
        policy,
        &[],
        &SimOptions::default(),
    )
    .map_err(|err| err.to_string())?;
    Ok(TxSimSummary::from(report))
}

/// Redacts a Tor v3 `.onion[:port]` address for safe display when screenshots or streaming are
/// active (e.g. `abcdef…wxyz.onion:16125`), keeping the prefix/suffix recognizable.
pub(crate) fn format_redacted_onion(addr: &str) -> String {
    let trimmed = addr.trim();
    let Some(split) = trimmed.rfind(".onion") else {
        return "hidden.onion".to_string();
    };
    let (host, suffix) = trimmed.split_at(split);
    let chars: Vec<char> = host.chars().collect();
    if chars.len() <= 12 {
        return format!("{host}{suffix}");
    }
    let head: String = chars.iter().take(6).collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}{suffix}")
}

/// Validates that a local dashboard/explorer bind string is strictly loopback and returns its
/// `http://<addr>/` URL. Refuses non-loopback hosts so local quick-launch is always fail-closed.
pub(crate) fn safe_local_explorer_url(bind_addr: &str) -> Option<String> {
    let trimmed = bind_addr.trim();
    let sock = trimmed.parse::<std::net::SocketAddr>().ok()?;
    if !sock.ip().is_loopback() {
        return None;
    }
    Some(format!("http://{sock}/"))
}

/// Canonical redacted balance string shown in Privacy Mode (`Shift+P`).
pub(crate) const MASKED_FLUX: &str = "•••• FLUX";
/// Canonical redacted unitless amount / secret value shown in Privacy Mode.
pub(crate) const MASKED_SHORT: &str = "••••";
/// Canonical redacted hash / txid / identifier shown in Privacy Mode.
pub(crate) const MASKED_ID: &str = "••••…••••";

/// Masks a transparent or Sapling Flux address while keeping only the standard public network
/// address prefix (`t1`, `t3`, `zs1`, etc.) and zero characters of the payload.
pub(crate) fn mask_address(raw: &str) -> String {
    let trimmed = raw.trim();
    for prefix in [
        "zregtestsapling1",
        "ztestsapling1",
        "zs1",
        "t1",
        "t3",
        "tm",
        "t2",
    ] {
        if trimmed.starts_with(prefix) {
            return format!("{prefix}{MASKED_ID}");
        }
    }
    MASKED_ID.to_string()
}

/// Returns the current user's `$HOME` (or `%USERPROFILE%` on Windows) without a trailing slash.
pub(crate) fn current_home_dir() -> Option<String> {
    let raw = std::env::var("HOME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })?;
    let trimmed = raw.trim_end_matches(['/', '\\']).to_string();
    if trimmed.is_empty() || trimmed == "/" {
        None
    } else {
        Some(trimmed)
    }
}

/// Replaces a leading `home` prefix in `path_str` with `~` on a true path boundary.
pub(crate) fn abbreviate_home_str_with(path_str: &str, home: Option<&str>) -> String {
    let Some(raw_home) = home else {
        return path_str.to_string();
    };
    let home = raw_home.trim_end_matches(['/', '\\']);
    if home.is_empty() || home == "/" {
        return path_str.to_string();
    }
    if path_str == home {
        return "~".to_string();
    }
    if let Some(rest) = path_str.strip_prefix(home) {
        if rest.starts_with('/') || rest.starts_with('\\') {
            return format!("~{rest}");
        }
    }
    path_str.to_string()
}

/// Replaces a leading `$HOME` prefix in `path` with `~` for safe terminal and log output.
pub(crate) fn abbreviate_home_path(path: &Path) -> String {
    let rendered = path.display().to_string();
    let home = current_home_dir();
    abbreviate_home_str_with(&rendered, home.as_deref())
}

/// Replaces every path-bounded occurrence of `home` inside arbitrary log or status prose with `~`.
pub(crate) fn redact_home_in_text_with(text: &str, home: Option<&str>) -> String {
    let Some(raw_home) = home else {
        return text.to_string();
    };
    let home = raw_home.trim_end_matches(['/', '\\']);
    if home.is_empty() || home == "/" || !text.contains(home) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(home) {
        let before = &rest[..pos];
        let after = &rest[pos + home.len()..];
        let before_ok = before.is_empty()
            || before.chars().next_back().is_some_and(|ch| {
                !(ch.is_ascii_alphanumeric() || ch == '/' || ch == '\\' || ch == '_' || ch == '-')
            });
        let after_ok = after.is_empty()
            || after.starts_with('/')
            || after.starts_with('\\')
            || after
                .chars()
                .next()
                .is_some_and(|ch| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'));
        out.push_str(before);
        if before_ok && after_ok {
            out.push('~');
        } else {
            out.push_str(home);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Replaces every path-bounded occurrence of `$HOME` inside `text` with `~`.
pub(crate) fn redact_home_in_text(text: &str) -> String {
    let home = current_home_dir();
    redact_home_in_text_with(text, home.as_deref())
}

/// Deterministic synthetic QR mosaic bit at `(x, y)` inside a `size x size` placeholder square.
/// Includes classic 7x7 finder corners and a fixed non-secret pattern so real QR payloads are
/// never encoded or drawn while masked.
pub(crate) fn synthetic_qr_module(x: usize, y: usize, size: usize) -> bool {
    if size < 15 || x >= size || y >= size {
        return false;
    }
    let in_finder = |fx: usize, fy: usize| -> Option<bool> {
        if x >= fx && x < fx + 7 && y >= fy && y < fy + 7 {
            let lx = x - fx;
            let ly = y - fy;
            let border = lx == 0 || lx == 6 || ly == 0 || ly == 6;
            let core = (2..=4).contains(&lx) && (2..=4).contains(&ly);
            return Some(border || core);
        }
        // 1-module quiet ring around each finder pattern.
        let near_x = x + 1 >= fx && x <= fx + 7;
        let near_y = y + 1 >= fy && y <= fy + 7;
        if near_x && near_y {
            return Some(false);
        }
        None
    };
    if let Some(bit) = in_finder(0, 0) {
        return bit;
    }
    if let Some(bit) = in_finder(size - 7, 0) {
        return bit;
    }
    if let Some(bit) = in_finder(0, size - 7) {
        return bit;
    }
    // Timing lines along row 6 and column 6.
    if x == 6 || y == 6 {
        return (x + y).is_multiple_of(2);
    }
    // Fixed deterministic decorative pattern (completely independent of any real QR payload).
    let mix = (x.wrapping_mul(37) ^ y.wrapping_mul(53) ^ (x.wrapping_mul(y).wrapping_mul(17)))
        .wrapping_add(x.wrapping_add(y) * 11);
    (mix & 0b11) == 0 || ((mix >> 3) & 0b11) == 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_chainstate::flatfiles::FlatFileStore;
    use fluxd_consensus::params::Network;
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{Transaction, TxIn, TxOut};
    use fluxd_storage::memory::MemoryStore;
    use std::sync::Arc;

    fn fresh_temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fluxd-tui-features-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn onion_redaction_and_loopback_explorer_guard() {
        let onion = "abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrstuvwx.onion:16125";
        let redacted = format_redacted_onion(onion);
        assert_eq!(redacted, "abcdef…uvwx.onion:16125");
        assert!(!redacted.contains("ghijklmn"));

        assert_eq!(
            safe_local_explorer_url("127.0.0.1:18080").as_deref(),
            Some("http://127.0.0.1:18080/")
        );
        assert_eq!(
            safe_local_explorer_url("[::1]:18080").as_deref(),
            Some("http://[::1]:18080/")
        );
        assert_eq!(safe_local_explorer_url("0.0.0.0:18080"), None);
        assert_eq!(safe_local_explorer_url("192.168.1.5:18080"), None);
        assert_eq!(safe_local_explorer_url("https://evil.example"), None);
    }

    #[test]
    fn timelock_countdown_and_empty_load_behave_cleanly() {
        assert!(
            format_locktime_countdown(1000, LocktimeKind::BlockHeight, 900, 0)
                .starts_with("100 blk")
        );
        assert!(
            format_locktime_countdown(1000, LocktimeKind::BlockHeight, 1000, 0)
                .starts_with("unlocked")
        );
        assert!(format_locktime_countdown(
            1_900_000_000,
            LocktimeKind::UnixTimestamp,
            0,
            1_899_996_400
        )
        .starts_with("in 1h"));

        let dir = tempfile::tempdir().unwrap();
        let chain = ChainState::new(
            Arc::new(MemoryStore::new()),
            FlatFileStore::new(dir.path(), 10_000_000).unwrap(),
            FlatFileStore::new_with_prefix(dir.path(), "undo", 10_000_000).unwrap(),
        );
        let wallet = Mutex::new(Wallet::load_or_create(dir.path(), Network::Regtest).unwrap());
        let mempool = Mutex::new(Mempool::new(1_000_000));
        let snap = load_timelock_snapshot(&chain, &mempool, &wallet, 500, 1_750_000_000);
        assert!(snap.rows.is_empty());
        assert!(snap.alerts.is_empty());
        assert!(snap.error.is_none());
    }

    #[test]
    fn dry_run_simulator_runs_lock_free_and_reports_rejection_for_missing_prevout() {
        let dir = fresh_temp_dir("sim");
        let blocks = FlatFileStore::new(&dir, 10_000_000).expect("blocks");
        let undo = FlatFileStore::new_with_prefix(&dir, "undo", 10_000_000).expect("undo");
        let store = Arc::new(MemoryStore::new());
        let chainstate = ChainState::new(store, blocks, undo);
        let params = fluxd_consensus::params::chain_params(Network::Regtest);
        let mempool = Mutex::new(Mempool::new(1024 * 1024));
        let policy = MempoolPolicy::standard(1_000, true);

        let tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: 0x892f_2085,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0x11; 32],
                    index: 0,
                },
                script_sig: vec![0x51],
                sequence: 0xffff_fffe,
            }],
            vout: vec![TxOut {
                value: 100_000,
                script_pubkey: vec![
                    0x76, 0xa9, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                    0x88, 0xac,
                ],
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
        let raw_hex = crate::tx_sim::hex_encode(&tx.consensus_encode().expect("encode tx"));
        let summary = run_tx_dry_run_hex(&raw_hex, &chainstate, &mempool, &params, &policy)
            .expect("simulate returns report");
        assert!(!summary.standard_valid);
        assert_eq!(summary.inputs.len(), 1);
        assert!(mempool.try_lock().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn privacy_masking_and_home_redaction_helpers() {
        assert_eq!(mask_address("t1abcXYZ1234567890"), "t1••••…••••");
        assert_eq!(mask_address("t3VaultExample99999"), "t3••••…••••");
        assert_eq!(mask_address("zs1saplingsecretaddress"), "zs1••••…••••");
        assert_eq!(mask_address("unknownprefix123"), MASKED_ID);

        assert_eq!(
            abbreviate_home_str_with("/home/operator/.fluxd-rust", Some("/home/operator")),
            "~/.fluxd-rust"
        );
        assert_eq!(
            abbreviate_home_str_with("/home/operator", Some("/home/operator/")),
            "~"
        );
        // Must not mangle sibling usernames sharing a prefix.
        assert_eq!(
            abbreviate_home_str_with("/home/operator2/.fluxd-rust", Some("/home/operator")),
            "/home/operator2/.fluxd-rust"
        );
        assert_eq!(
            abbreviate_home_str_with("/var/lib/fluxd", Some("/home/operator")),
            "/var/lib/fluxd"
        );

        let log_line = "Startup: begin (data_dir=/home/operator/.fluxd-rust, conf=/home/operator/.fluxd-rust/flux.conf)";
        assert_eq!(
            redact_home_in_text_with(log_line, Some("/home/operator")),
            "Startup: begin (data_dir=~/.fluxd-rust, conf=~/.fluxd-rust/flux.conf)"
        );
        assert_eq!(
            redact_home_in_text_with(
                "path=/backup/home/operator/x and /home/operator2/y",
                Some("/home/operator")
            ),
            "path=/backup/home/operator/x and /home/operator2/y"
        );

        // Synthetic placeholder QR has classic finder corners and is deterministic.
        assert!(synthetic_qr_module(0, 0, 21));
        assert!(synthetic_qr_module(3, 3, 21));
        assert!(!synthetic_qr_module(1, 1, 21));
        assert!(synthetic_qr_module(20, 0, 21));
        assert!(synthetic_qr_module(0, 20, 21));
        assert!(!synthetic_qr_module(7, 0, 21));
    }
}
