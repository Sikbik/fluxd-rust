//! Versioned wallet recovery. A bundle is a private directory with an exact manifest,
//! a completion marker binding that manifest, and the original wallet files. SHA-256
//! detects incomplete copies and corruption. Only restore bundles from a trusted source.
//! Wallet encryption, passphrases and the separate SSP Key backup still apply.

mod files;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use fluxd_consensus::params::Network;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{Wallet, WalletError, WALLET_FILE_NAME, WALLET_REKEY_JOURNAL_FILE_NAME};
use crate::coin_control::COIN_CONTROL_FILE_NAME;
use crate::fluxnode_manager::{FluxnodeManagerStore, FLUXNODE_MANAGER_FILE_NAME};
use crate::pq_timelock::{PqTimelockVaultStore, PQ_TIMELOCK_VAULTS_FILE_NAME};
use crate::pq_vault::{PqVaultStore, PQ_VAULT_FILE_NAME};
use crate::ssp::{SspVaultState, SSP_VAULT_FILE_NAME};
use files::{directory, exists, new_dir, new_file, open_regular, Stage};
use WalletError::InvalidData;

const PAYLOADS: [&str; 6] = [
    WALLET_FILE_NAME,
    COIN_CONTROL_FILE_NAME,
    FLUXNODE_MANAGER_FILE_NAME,
    PQ_VAULT_FILE_NAME,
    PQ_TIMELOCK_VAULTS_FILE_NAME,
    SSP_VAULT_FILE_NAME,
];
const VERSION: u32 = 1;
const MANIFEST: &str = "manifest.json";
const COMPLETE: &str = "COMPLETE";
const MAX_FILES: usize = 16_384;
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
// Live payloads are decoded for validation. Older generations stream through
// a fixed-size buffer and can use formats predating the current node.
const MAX_WALLET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_SIDECAR_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    network: String,
    files: Vec<Entry>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    bytes: u64,
    sha256: String,
}

fn network_name(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet",
        Network::Regtest => "regtest",
    }
}

fn payload_name(name: &str) -> Result<bool, WalletError> {
    if PAYLOADS.contains(&name) {
        return Ok(true);
    }
    for base in PAYLOADS {
        if let Some(suffix) = name
            .strip_prefix(base)
            .and_then(|s| s.strip_prefix(".bak."))
        {
            if suffix.is_empty()
                || name.len() > 255
                || name.contains("..")
                || name.ends_with('.')
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            {
                return Err(InvalidData("unsafe wallet backup filename"));
            }
            return Ok(true);
        }
    }
    Ok(false)
}

// Use actual directory entries, not manifest strings, as path components. Only the
// data directory may contain unrelated files. Never recurse into previous bundles.
fn inventory(dir: &Path, bundle: bool) -> Result<BTreeSet<String>, WalletError> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy();
        if !payload_name(&name)? {
            if bundle && !matches!(&*name, MANIFEST | COMPLETE) {
                return Err(InvalidData("unexpected file in recovery bundle"));
            }
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err(InvalidData(
                "wallet recovery files must be regular, non-link files",
            ));
        }
        if !names.insert(name.into_owned()) || names.len() > MAX_FILES {
            return Err(InvalidData("duplicate or excessive recovery files"));
        }
    }
    Ok(names)
}

pub(crate) fn backups_dir(
    data_dir: &Path,
    export_dir: Option<&Path>,
) -> Result<PathBuf, WalletError> {
    if let Some(explicit) = export_dir {
        return directory(explicit);
    }
    let dir = data_dir.join("backups");
    if !exists(&dir)? {
        new_dir(&dir)?;
        File::open(data_dir)?.sync_all()?;
    }
    directory(&dir)
}

fn check_journal(dir: &Path) -> Result<(), WalletError> {
    if exists(&dir.join(WALLET_REKEY_JOURNAL_FILE_NAME))? {
        return Err(InvalidData(
            "restart to finish pending wallet rekey before backup",
        ));
    }
    Ok(())
}

// Hash exactly the bytes copied without decrypting, reserializing, or collecting
// all the historical vault files in memory. A short or growing source is an error.
fn copy_payload(
    source: &Path,
    stage: &Stage,
    name: &str,
    expected_size: Option<u64>,
) -> Result<Entry, WalletError> {
    let mut input = open_regular(&source.join(name))?;
    let size = input.metadata()?.len();
    if expected_size.is_some_and(|n| n != size) {
        return Err(InvalidData("wallet recovery size mismatch"));
    }
    if PAYLOADS.contains(&name) {
        let limit = if name == WALLET_FILE_NAME {
            MAX_WALLET_BYTES
        } else {
            MAX_SIDECAR_BYTES
        };
        if size > limit {
            return Err(InvalidData(
                "wallet or sidecar exceeds recovery validation limit",
            ));
        }
    }
    let mut output = new_file(&stage.path.join(name))?;
    let mut hash = Sha256::new();
    let mut buffer = Zeroizing::new(vec![0u8; 64 * 1024]);
    let mut remaining = size;
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        input.read_exact(&mut buffer[..count])?;
        hash.update(&buffer[..count]);
        output.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    if input.read(&mut buffer[..1])? != 0 {
        return Err(InvalidData("wallet recovery source changed while copying"));
    }
    output.sync_all()?;
    Ok(Entry {
        name: name.to_owned(),
        bytes: size,
        sha256: format!("{:x}", hash.finalize()),
    })
}

fn read_bounded(path: &Path, limit: u64) -> Result<Zeroizing<Vec<u8>>, WalletError> {
    let file = open_regular(path)?;
    let size = file.metadata()?.len();
    if size > limit {
        return Err(InvalidData("wallet recovery file exceeds size limit"));
    }
    let mut bytes = Zeroizing::new(vec![0u8; size as usize]);
    let mut reader = file.take(size + 1);
    reader.read_exact(&mut bytes)?;
    if reader.read(&mut [0u8])? != 0 {
        return Err(InvalidData("recovery metadata changed while reading"));
    }
    Ok(bytes)
}

// Decode only the private staged copy. Never run load_or_create, replay a journal,
// migrate a sidecar, or echo a parser error that might contain a key or a label.
// Historical files are opaque: they may require older wallet keys and formats.
fn validate_snapshot(dir: &Path, network: Network) -> Result<(), WalletError> {
    let path = dir.join(WALLET_FILE_NAME);
    let bytes = read_bounded(&path, MAX_WALLET_BYTES)?;
    let wallet = Wallet::decode(&path, network, &bytes)
        .map_err(|_| InvalidData("invalid wallet, coin control data, or wallet network"))?;
    drop(bytes);
    let sealed = wallet.is_encrypted() && wallet.header_mac.is_some();
    let check = |unsealed: bool, mac: Option<&str>| {
        if sealed
            && (unsealed
                || !mac.is_some_and(|m| m.len() == 64 && m.bytes().all(|b| b.is_ascii_hexdigit())))
        {
            return Err(InvalidData(
                "encrypted wallet requires sealed sidecars with a valid MAC field",
            ));
        }
        Ok(())
    };
    if let Some(store) =
        PqVaultStore::load(dir).map_err(|_| InvalidData("invalid hash vault data"))?
    {
        check(
            store.has_unsealed_secrets(),
            store.integrity_mac_hex.as_deref(),
        )?;
    }
    if let Some(store) =
        PqTimelockVaultStore::load(dir).map_err(|_| InvalidData("invalid timelock data"))?
    {
        check(
            store.has_unsealed_secrets(),
            store.integrity_mac_hex.as_deref(),
        )?;
    }
    if let Some(store) = SspVaultState::load(dir).map_err(|_| InvalidData("invalid SSP data"))? {
        check(
            store.has_unsealed_secrets(),
            store.integrity_mac_hex.as_deref(),
        )?;
    }
    if let Some(store) =
        FluxnodeManagerStore::load(dir).map_err(|_| InvalidData("invalid FluxNode data"))?
    {
        check(
            store.has_unsealed_secrets(),
            store.integrity_mac_hex.as_deref(),
        )?;
    }
    Ok(())
}

fn marker(raw_manifest: &[u8]) -> String {
    format!("{:x}\n", Sha256::digest(raw_manifest))
}

fn write_metadata(path: &Path, contents: &[u8]) -> Result<(), WalletError> {
    let mut file = new_file(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

fn write_bundle(dir: &Path, network: Network, stage: Stage) -> Result<(), WalletError> {
    let names = inventory(dir, false)?;
    if !names.contains(WALLET_FILE_NAME) {
        return Err(InvalidData(
            "wallet.dat missing from selected data directory",
        ));
    }
    let mut manifest = Manifest {
        version: VERSION,
        network: network_name(network).into(),
        files: Vec::with_capacity(names.len()),
    };
    for name in &names {
        manifest.files.push(copy_payload(dir, &stage, name, None)?);
    }
    validate_snapshot(&stage.path, network)?;
    let raw = serde_json::to_vec_pretty(&manifest)
        .map_err(|_| InvalidData("failed to encode wallet manifest"))?;
    if raw.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(InvalidData("wallet recovery manifest too large"));
    }
    write_metadata(&stage.path.join(MANIFEST), &raw)?;
    write_metadata(&stage.path.join(COMPLETE), marker(&raw).as_bytes())?;
    stage.publish()
}

/// The caller holds the PQ, SSP and wallet locks, in that order. This is also
/// the path for the automatic backup before an HD upgrade or seed replacement.
pub(super) fn backup_locked(wallet: &mut Wallet, destination: &Path) -> Result<(), WalletError> {
    wallet.lock_if_expired();
    let dir = wallet.data_dir();
    check_journal(&dir)?;
    let stage = Stage::new(destination, None)?;
    if stage.destination.parent() == Some(fs::canonicalize(&dir)?.as_path()) {
        let name = stage
            .destination
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if payload_name(name)? || matches!(name, "backups" | WALLET_REKEY_JOURNAL_FILE_NAME) {
            return Err(InvalidData(
                "backup destination conflicts with wallet storage",
            ));
        }
    }
    // Wallet mutations already persist synchronously. Preserve the exact committed
    // bytes (including older wallet formats and nonces) even for unlocked wallets.
    // A newly initialized HD wallet may not have had its first save yet.
    if !exists(&wallet.path)? {
        wallet.save()?;
    } else if wallet.is_encrypted() && !wallet.is_unlocked_in_memory() {
        wallet.verify_locked_secrets_coverage()?;
    }
    write_bundle(&dir, wallet.network(), stage)
}

pub(super) fn automatic_backup(
    wallet: &mut Wallet,
    prefix: &str,
) -> Result<Option<String>, WalletError> {
    let dir = wallet.data_dir();
    check_journal(&dir)?;
    if inventory(&dir, false)?.is_empty() && !wallet.has_populated_state() {
        return Ok(None);
    }
    let tag = crate::crypto_rng::random_array::<8>()
        .map_err(|_| InvalidData("backup entropy unavailable"))?;
    let name = format!(
        "wallet-{prefix}-{}-{}.bundle",
        super::current_unix_seconds(),
        crate::ssp::hex_encode(&*tag)
    );
    let destination = backups_dir(&dir, None)?.join(name);
    backup_locked(wallet, &destination)?;
    Ok(Some(destination.display().to_string()))
}

/// The wizard can select a different node. Never create, flush or upgrade its
/// wallet. Hold its daemon lock throughout the copy, even when its wallet is locked.
pub(crate) fn backup_inactive(data_dir: &Path, network: Network) -> Result<PathBuf, WalletError> {
    let dir = directory(data_dir)?;
    let lock_path = dir.join(crate::DATA_DIR_LOCK_FILE_NAME);
    let lock = if exists(&lock_path)? {
        open_regular(&lock_path)?
    } else {
        new_file(&lock_path)?
    };
    lock.try_lock()
        .map_err(|_| InvalidData("cannot exclusively lock selected data directory"))?;
    check_journal(&dir)?;
    if !exists(&dir.join(WALLET_FILE_NAME))? {
        return Err(InvalidData(
            "wallet.dat missing from selected data directory",
        ));
    }
    let destination = backups_dir(&dir, None)?.join(format!(
        "wallet-backup-{}.bundle",
        super::current_unix_seconds()
    ));
    write_bundle(&dir, network, Stage::new(&destination, None)?)?;
    Ok(destination)
}

/// Offline only. The data directory must not exist, including as an empty
/// directory or dangling symlink. A racing daemon or restore wins or loses the
/// entire directory, never individual wallet files.
pub(crate) fn restore(
    bundle: &Path,
    destination: &Path,
    network: Network,
) -> Result<(), WalletError> {
    let bundle = directory(bundle)?;
    if bundle
        .file_name()
        .is_some_and(|s| s.to_string_lossy().starts_with(files::STAGE_PREFIX))
    {
        return Err(InvalidData("incomplete recovery staging directory"));
    }
    let raw = read_bounded(&bundle.join(MANIFEST), MAX_MANIFEST_BYTES)?;
    let completion = read_bounded(&bundle.join(COMPLETE), 65)?;
    if completion.as_slice() != marker(&raw).as_bytes() {
        return Err(InvalidData(
            "incomplete recovery bundle or manifest digest mismatch",
        ));
    }
    let manifest: Manifest = serde_json::from_slice(&raw)
        .map_err(|_| InvalidData("invalid wallet recovery manifest"))?;
    if manifest.version != VERSION || manifest.network != network_name(network) {
        return Err(InvalidData("unsupported recovery version or wrong network"));
    }
    let names = inventory(&bundle, true)?;
    if !names.contains(WALLET_FILE_NAME) || names.iter().ne(manifest.files.iter().map(|e| &e.name))
    {
        return Err(InvalidData(
            "recovery manifest does not match the exact wallet file set",
        ));
    }
    let stage = Stage::new(destination, Some(&bundle))?;
    for entry in manifest.files {
        let copied = copy_payload(&bundle, &stage, &entry.name, Some(entry.bytes))?;
        if entry != copied {
            return Err(InvalidData("wallet recovery SHA-256 digest mismatch"));
        }
    }
    validate_snapshot(&stage.path, network)?;
    stage.publish()
}

// Preserve the wallet encryption warning even if a bundle is incomplete. A user
// who deleted wallet.dat may still have plaintext vault or custom operator keys.
pub(super) fn unencrypted_backups(dir: &Path) -> Vec<String> {
    let root = dir.join("backups");
    if !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir()
            && (name.starts_with(files::STAGE_PREFIX) || entry.path().join(MANIFEST).is_file())
        {
            let Ok(files) = fs::read_dir(entry.path()) else {
                continue;
            };
            for file in files.flatten() {
                let filename = file.file_name().to_string_lossy().into_owned();
                if file.file_type().is_ok_and(|f| f.is_file())
                    && payload_name(&filename).unwrap_or(false)
                    && unencrypted(&file.path(), filename.split(".bak.").next().unwrap_or(""))
                {
                    found.push(format!("{name}/{filename}"));
                }
            }
        } else if kind.is_file() {
            let payload = if (name.starts_with("wallet-pre-restore-")
                || name.starts_with("wallet-pre-hd-upgrade-"))
                && name.ends_with(".dat")
            {
                Some(WALLET_FILE_NAME)
            } else if name.starts_with("pre-restore-") || name.starts_with("pre-hd-upgrade-") {
                PAYLOADS.into_iter().find(|p| name.ends_with(p))
            } else {
                None
            };
            if payload.is_some_and(|p| unencrypted(&entry.path(), p)) {
                found.push(name);
            }
        }
    }
    found.sort();
    found
}

fn unencrypted(path: &Path, payload: &str) -> bool {
    match payload {
        WALLET_FILE_NAME => {
            let mut header = [0u8; 14];
            File::open(path)
                .and_then(|mut f| f.read_exact(&mut header))
                .is_ok()
                && (header[13] == 0
                    || u32::from_le_bytes([header[0], header[1], header[2], header[3]]) <= 10)
        }
        PQ_VAULT_FILE_NAME => PqVaultStore::load_from_path(path)
            .ok()
            .flatten()
            .is_some_and(|s| s.has_unsealed_secrets()),
        PQ_TIMELOCK_VAULTS_FILE_NAME => PqTimelockVaultStore::load_from_path(path)
            .ok()
            .flatten()
            .is_some_and(|s| s.has_unsealed_secrets()),
        SSP_VAULT_FILE_NAME => SspVaultState::load_from_path(path)
            .ok()
            .flatten()
            .is_some_and(|s| s.has_unsealed_secrets()),
        FLUXNODE_MANAGER_FILE_NAME => FluxnodeManagerStore::load_from_path(path)
            .ok()
            .flatten()
            .is_some_and(|s| s.has_unsealed_secrets()),
        _ => false,
    }
}

pub(crate) const BACKUP_NOTE: &str = concat!(
    "Keep the entire backup directory private. Older files may contain plaintext keys. ",
    "Run fluxd-rust wallet restore-bundle --help for offline recovery."
);

pub(crate) const HELP: &str = concat!(
    "  Wallet backup takes a directory name under backups/ or --export-dir. Keep the whole folder private.\n",
    "  Older files may contain plaintext keys. Keep the wallet passphrase and separate SSP Key backup.\n",
    "  fluxd-rust wallet [--network mainnet|testnet|regtest] --data-dir <new-dir> restore-bundle <bundle-dir>\n",
    "  Restore offline to a new directory. SHA-256 detects corruption. Use only trusted bundles."
);

pub(crate) fn restore_cli(opts: &crate::cli::ClientOpts, args: &[String]) -> Result<(), String> {
    if matches!(args, [arg] if matches!(arg.as_str(), "--help" | "-h")) {
        println!("{HELP}");
        return Ok(());
    }
    let [bundle] = args else {
        return Err(HELP.to_string());
    };
    if !opts.data_dir_set
        || opts.conf_path.is_some()
        || opts.rpc_addr.is_some()
        || opts.rpc_user.is_some()
        || opts.rpc_pass.is_some()
        || opts.allow_plaintext_rpc
    {
        return Err(HELP.to_string());
    }
    restore(Path::new(bundle), &opts.data_dir, opts.network)
        .map_err(|err| format!("Wallet restore failed: {err}"))?;
    if opts.json {
        println!(
            "{}",
            serde_json::json!({"restored": true, "network": network_name(opts.network), "version": VERSION})
        );
    } else {
        println!(
            "Verified and restored the {} wallet bundle. Sync the node and unlock any encrypted wallet to verify its private keys and vaults.",
            network_name(opts.network)
        );
    }
    Ok(())
}
