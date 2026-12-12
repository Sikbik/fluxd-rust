//! Storage and recovery for legacy hash-locked P2SH vaults. The original
//! `pq` filenames and derivation domains remain stable for existing wallets.
//!
//! ## Construction
//! ```text
//! redeemScript (70 bytes):
//!   OP_SHA256 <32-byte SHA-256(preimage)> OP_EQUALVERIFY <33-byte compressed pubkey> OP_CHECKSIG
//!
//! scriptPubKey (23 bytes, standard P2SH `t3...`):
//!   OP_HASH160 <HASH160(redeemScript)> OP_EQUAL
//!
//! scriptSig (~177 bytes, standard P2SH push-only):
//!   <low-S DER ECDSA sig || SIGHASH_ALL> <32-byte secret preimage> <70-byte redeemScript>
//! ```
//!
//! ## Disclosure and custody
//! Before a spend, P2SH publishes a 160-bit script hash. A signed transaction
//! discloses its redeem script, public key and preimage to every recipient.
//! Rejection, replacement and reorganization cannot reverse disclosure.
//! Sweep all outputs together and retire the address. ECDSA remains the
//! signature algorithm. A hash lock provides no post-quantum guarantee.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fluxd_consensus::params::Network;
use secp256k1::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const PQ_VAULT_FILE_NAME: &str = "pq_vault.json";
const PQ_VAULT_SEAL_AAD: &[u8] = b"fluxd-pq-vault-v1";

pub use fluxd_vaults::pq_vault::*;
pub use fluxd_wallet::mnemonic::*;

/// Process-wide serialization lock for `pq_vault.json` read-modify-write operations
/// shared across RPC and TUI threads.
pub fn pq_vault_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Lists all regular non-symlink timestamped PQ vault backups (`pq_vault.json.bak.*`)
/// in `data_dir`, sorted deterministically by filename.
pub fn pq_vault_backup_paths(data_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let prefix = format!("{PQ_VAULT_FILE_NAME}.bak.");
    let entries = match fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "failed to scan {} for pq vault backups: {err}",
                data_dir.display()
            ));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(&prefix) || name_str.contains(".stage.") {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("failed to inspect {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        paths.push(path);
    }
    paths.sort();
    Ok(paths)
}

pub fn stage_encrypt_pq_vault_unlocked(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
) -> Result<Option<crate::wallet::StagedPrivateFile>, String> {
    let Some(mut store) = PqVaultStore::load(data_dir)? else {
        return Ok(None);
    };
    // Even a store with no local records may hold the only seed for legacy recovery.
    store.seal_secrets_with_key(network, key)?;
    let json = serde_json::to_string_pretty(&store)
        .map_err(|e| format!("failed to serialize pq vault: {e}"))?;
    let path = PqVaultStore::path_for(data_dir);
    let staged = crate::wallet::StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

pub fn stage_encrypt_pq_vault_backups_unlocked(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
) -> Result<Vec<crate::wallet::StagedPrivateFile>, String> {
    let mut staged = Vec::new();
    for path in pq_vault_backup_paths(data_dir)? {
        let Some(mut store) = PqVaultStore::load_from_path(&path)? else {
            continue;
        };
        if !store.has_unsealed_secrets() {
            continue;
        }
        store.seal_secrets_with_key(network, key)?;
        let json = serde_json::to_string_pretty(&store).map_err(|e| {
            format!(
                "failed to serialize pq vault backup {}: {e}",
                path.display()
            )
        })?;
        let file = crate::wallet::StagedPrivateFile::stage(&path, json.as_bytes())
            .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
        staged.push(file);
    }
    Ok(staged)
}

pub fn stage_reencrypt_pq_vault_unlocked(
    data_dir: &Path,
    network: Network,
    old_key: &[u8; 32],
    new_key: &[u8; 32],
    require_sealed: bool,
) -> Result<Option<crate::wallet::StagedPrivateFile>, String> {
    let Some(mut store) = PqVaultStore::load(data_dir)? else {
        return Ok(None);
    };
    if require_sealed && (store.has_unsealed_secrets() || store.integrity_mac_hex.is_none()) {
        return Err(
            "pq_vault.json is unsealed or missing integrity MAC while wallet sidecars are sealed; refusing to re-encrypt possible downgrade"
                .to_string(),
        );
    }
    store.unseal_secrets_with_key(network, old_key)?;
    store.seal_secrets_with_key(network, new_key)?;
    let json = serde_json::to_string_pretty(&store)
        .map_err(|e| format!("failed to serialize pq vault: {e}"))?;
    let path = PqVaultStore::path_for(data_dir);
    let staged = crate::wallet::StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

pub fn stage_reencrypt_pq_vault_backups_unlocked(
    data_dir: &Path,
    network: Network,
    old_key: &[u8; 32],
    new_key: &[u8; 32],
    require_sealed: bool,
) -> Result<Vec<crate::wallet::StagedPrivateFile>, String> {
    let mut staged = Vec::new();
    for path in pq_vault_backup_paths(data_dir)? {
        // L7: Log and skip unverifiable/corrupt/downgraded backup files rather than aborting
        // live DEK rotation or laundering tampered backups under the new DEK.
        let mut store = match PqVaultStore::load_from_path(&path) {
            Ok(Some(store)) => store,
            Ok(None) => continue,
            Err(err) => {
                log_error!(
                    "SECURITY ALERT: skipping unreadable hash vault backup {} during key rotation: {err}",
                    path.display()
                );
                continue;
            }
        };
        if require_sealed && (store.has_unsealed_secrets() || store.integrity_mac_hex.is_none()) {
            log_error!(
                "SECURITY ALERT: skipping unsealed or unauthenticated hash vault backup {} during key rotation",
                path.display()
            );
            continue;
        }
        if let Err(err) = store.unseal_secrets_with_key(network, old_key) {
            log_error!(
                "SECURITY ALERT: skipping unverifiable hash vault backup {} during key rotation: {err}",
                path.display()
            );
            continue;
        }
        store.seal_secrets_with_key(network, new_key)?;
        let json = serde_json::to_string_pretty(&store).map_err(|e| {
            format!(
                "failed to serialize pq vault backup {}: {e}",
                path.display()
            )
        })?;
        let file = crate::wallet::StagedPrivateFile::stage(&path, json.as_bytes())
            .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
        staged.push(file);
    }
    Ok(staged)
}

pub fn verify_sealed_pq_vault_with_key(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
) -> Result<(), String> {
    let Some(store) = PqVaultStore::load(data_dir)? else {
        return Ok(());
    };
    if store.has_unsealed_secrets() {
        return Err(
            "pq_vault.json contains unsealed plaintext secrets while wallet sidecars are sealed; possible downgrade or tampering"
                .to_string(),
        );
    }
    let payload = store.canonical_mac_payload()?;
    let expected = crate::wallet::Wallet::compute_sidecar_mac_with_key(
        network,
        key,
        PQ_VAULT_MAC_DOMAIN,
        &payload,
    );
    store.verify_integrity_mac_bytes(expected, true)
}

pub fn has_populated_vaults(data_dir: &Path) -> bool {
    let path = PqVaultStore::path_for(data_dir);
    if !path.exists() {
        return false;
    }
    match PqVaultStore::load(data_dir) {
        Ok(Some(store)) => !store.vaults.is_empty(),
        Ok(None) => false,
        Err(_) => true,
    }
}

pub fn reseal_pq_vault_backups_with_wallet(
    data_dir: &Path,
    wallet: &crate::wallet::Wallet,
) -> Result<(), String> {
    if !wallet.is_encrypted() || wallet.sidecars_sealed() {
        return Ok(());
    }
    for path in pq_vault_backup_paths(data_dir)? {
        let Some(mut store) = PqVaultStore::load_from_path(&path)? else {
            continue;
        };
        if !store.has_unsealed_secrets() {
            continue;
        }
        if store.is_sealed() {
            store.unseal_with_wallet(wallet)?;
        }
        store.seal_with_wallet(wallet)?;
        let json = serde_json::to_string_pretty(&store).map_err(|e| {
            format!(
                "failed to serialize pq vault backup {}: {e}",
                path.display()
            )
        })?;
        crate::wallet::write_private_file_atomic(&path, json.as_bytes())
            .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Dedicated Hash Vault Store (`pq_vault.json`, independent of SSP)
// ---------------------------------------------------------------------------

const PQ_VAULT_MAC_DOMAIN: &[u8] = b"fluxd-pq-vault-mac-v1";

/// Non-secret, mutable bookkeeping shared by both vault stores. Like pending
/// txids this is outside the key MAC so a locked wallet can update it. Treat
/// every locator as a hint and verify the actual spend against chainstate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct VaultSpend {
    pub preimage_exposed: bool,
    /// Recovery lacked a complete index or reached the history scan limit.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exposure_unknown: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exposed_branches: Vec<crate::pq_timelock::TimelockSpendBranch>,
    /// Retain the input set across eviction and disconnect so a later
    /// replacement can be identified independently of the local txid.
    pub attempted_txid: Option<String>,
    /// Chain tip used to construct the transaction's expiry height.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_height: Option<u32>,
    pub inputs: Vec<VaultInput>,
    pub confirmed_height: Option<u32>,
    pub confirmed_block_hash: Option<String>,
    /// Last proof awaiting revalidation, never a current confirmation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_hint: Option<VaultSpendHint>,
    /// A bounded scan could not finish checking the wallet's spend history.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub scan_deferred: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VaultSpendHint {
    pub height: u32,
    pub block_hash: String,
    pub txid: String,
    pub archived: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VaultInput {
    pub txid: String,
    pub index: u32,
    pub height: Option<u32>,
}

impl VaultSpend {
    pub(crate) fn verification_pending(&self) -> bool {
        self.scan_deferred || self.verification_hint.is_some()
    }

    pub(crate) fn reuse_warning(&self) -> Option<&'static str> {
        if self.preimage_exposed {
            Some("Preimage exposed. Do not reuse this vault.")
        } else if self.exposure_unknown {
            Some("Recovery history incomplete. Do not reuse this vault.")
        } else {
            None
        }
    }

    pub fn expose(&mut self, branch: Option<crate::pq_timelock::TimelockSpendBranch>) {
        self.preimage_exposed = true;
        self.exposure_unknown = false;
        if let Some(branch) = branch {
            if !self.exposed_branches.contains(&branch) {
                self.exposed_branches.push(branch);
            }
        }
    }
}

pub(crate) type VaultSpends = std::collections::BTreeMap<String, VaultSpend>;

#[derive(Clone, Serialize, Deserialize)]
pub struct PqVaultStore {
    #[serde(default = "default_pq_store_version")]
    pub version: u32,
    pub master_seed_hex: String,
    /// Active HD wallet 4-byte master fingerprint hex when this PQ vault store was derived from
    /// the wallet's unified BIP-39 HD seed (`None` for independent/rotated/recovered seeds) (H4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hd_fingerprint_hex: Option<String>,
    #[serde(default)]
    pub next_single_index: u32,
    #[serde(default)]
    pub next_multisig_index: u32,
    #[serde(default)]
    pub vaults: Vec<crate::ssp::PqVaultRecord>,
    #[serde(default, skip_serializing_if = "VaultSpends::is_empty")]
    pub(crate) spends: VaultSpends,
    /// DEK-derived HMAC-SHA256 tag authenticating the sealed store against tampering and
    /// plaintext downgrade attacks (M1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_mac_hex: Option<String>,
}

impl std::fmt::Debug for PqVaultStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqVaultStore")
            .field("version", &self.version)
            .field("master_seed_hex", &"<redacted>")
            .field("hd_fingerprint_hex", &self.hd_fingerprint_hex)
            .field("next_single_index", &self.next_single_index)
            .field("next_multisig_index", &self.next_multisig_index)
            .field("vaults_count", &self.vaults.len())
            .field("has_integrity_mac", &self.integrity_mac_hex.is_some())
            .finish()
    }
}

impl Drop for PqVaultStore {
    fn drop(&mut self) {
        self.master_seed_hex.zeroize();
        for vault in &mut self.vaults {
            for pre in &mut vault.preimages_hex {
                pre.zeroize();
            }
        }
    }
}

fn default_pq_store_version() -> u32 {
    1
}

impl PqVaultStore {
    pub fn path_for(data_dir: &Path) -> PathBuf {
        data_dir.join(PQ_VAULT_FILE_NAME)
    }

    pub fn from_seed(seed: &[u8]) -> Result<Self, String> {
        if seed.len() != 32 {
            return Err(
                "Hash vault master seed must be exactly 32 bytes (256-bit entropy)".to_string(),
            );
        }
        Self::from_seed_for_recovery(seed)
    }

    /// Reconstructs a PQ store from a recovery seed (accepts 32-byte canonical seeds as well as
    /// legacy 16..=64-byte backups so existing users can always restore their addresses).
    pub fn from_seed_for_recovery(seed: &[u8]) -> Result<Self, String> {
        if seed.len() < 16 || seed.len() > 64 {
            return Err("Hash vault recovery seed must be between 16 and 64 bytes".to_string());
        }
        Ok(Self {
            version: 1,
            master_seed_hex: crate::ssp::hex_encode(seed),
            hd_fingerprint_hex: None,
            next_single_index: 0,
            next_multisig_index: 0,
            vaults: Vec::new(),
            spends: VaultSpends::new(),
            integrity_mac_hex: None,
        })
    }

    fn canonical_mac_payload(&self) -> Result<Vec<u8>, String> {
        #[derive(Serialize)]
        struct MacView<'a> {
            version: u32,
            master_seed_hex: &'a str,
            hd_fingerprint_hex: &'a Option<String>,
            next_single_index: u32,
            next_multisig_index: u32,
            vaults: Vec<crate::ssp::PqVaultMacView<'a>>,
        }
        serde_json::to_vec(&MacView {
            version: self.version,
            master_seed_hex: &self.master_seed_hex,
            hd_fingerprint_hex: &self.hd_fingerprint_hex,
            next_single_index: self.next_single_index,
            next_multisig_index: self.next_multisig_index,
            vaults: self
                .vaults
                .iter()
                .map(crate::ssp::PqVaultRecord::mac_view)
                .collect(),
        })
        .map_err(|e| format!("failed to serialize pq vault MAC payload: {e}"))
    }

    fn verify_integrity_mac_bytes(
        &self,
        expected_mac: [u8; 32],
        require_mac: bool,
    ) -> Result<(), String> {
        let Some(mac_hex) = self.integrity_mac_hex.as_deref() else {
            if require_mac {
                return Err(
                    "pq_vault.json is missing its integrity MAC while wallet is sealed; possible tampering or downgrade"
                        .to_string(),
                );
            }
            return Ok(());
        };
        let raw = crate::ssp::hex_decode(mac_hex)
            .map_err(|_| "pq_vault.json has malformed integrity_mac_hex".to_string())?;
        let actual: [u8; 32] = raw
            .try_into()
            .map_err(|_| "pq_vault.json integrity_mac_hex has invalid length".to_string())?;
        if !crate::hd_wallet::ct_eq_32(&actual, &expected_mac) {
            return Err(
                "pq_vault.json failed integrity MAC verification; possible tampering or corruption"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Writes a timestamped `0o600` backup before recovery switches to another seed.
    /// When `wallet` is encrypted, ensures the backup on disk is ALWAYS sealed (never plaintext).
    pub fn backup_timestamped_with_wallet(
        &self,
        data_dir: &Path,
        wallet: &crate::wallet::Wallet,
    ) -> Result<PathBuf, String> {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let live_path = Self::path_for(data_dir);
        let bytes = if live_path.exists() {
            // Preserve the exact on-disk (already sealed if wallet is encrypted) representation.
            fs::read(&live_path)
                .map_err(|e| format!("failed to read {} for backup: {e}", live_path.display()))?
        } else if wallet.is_encrypted() {
            let mut sealed = self.clone();
            sealed.seal_with_wallet(wallet)?;
            serde_json::to_vec_pretty(&sealed)
                .map_err(|e| format!("failed to serialize sealed pq vault backup: {e}"))?
        } else {
            serde_json::to_vec_pretty(self)
                .map_err(|e| format!("failed to serialize pq vault backup: {e}"))?
        };
        for suffix in 0u32..1000 {
            let name = if suffix == 0 {
                format!("{PQ_VAULT_FILE_NAME}.bak.{ts}")
            } else {
                format!("{PQ_VAULT_FILE_NAME}.bak.{ts}.{suffix}")
            };
            let path = data_dir.join(name);
            match crate::wallet::write_private_file_new(&path, &bytes) {
                Ok(()) => return Ok(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!(
                        "failed to write pq vault backup {}: {err}",
                        path.display()
                    ));
                }
            }
        }
        Err("could not allocate unique pq_vault backup filename".to_string())
    }

    pub fn master_seed_bytes(&self) -> Result<Vec<u8>, String> {
        let raw = crate::ssp::hex_decode(&self.master_seed_hex)?;
        if raw.len() < 16 {
            return Err("PQ master_seed_hex is too short".to_string());
        }
        Ok(raw)
    }

    /// Preserve the exact entropy of older vaults. Non-BIP-39 lengths can
    /// only be exported as hex. Never pad or truncate the original seed.
    pub fn backup_words(&self) -> Result<Vec<&'static str>, String> {
        let raw = zeroize::Zeroizing::new(self.master_seed_bytes()?);
        match raw.len() {
            16 | 20 | 24 | 28 | 32 => entropy_to_bip39(&raw),
            16..=64 => Ok(Vec::new()),
            _ => Err("Invalid Hash Vault seed length.".into()),
        }
    }

    pub fn load_from_path(path: &Path) -> Result<Option<Self>, String> {
        if !path
            .try_exists()
            .map_err(|e| format!("failed to inspect {}: {e}", path.display()))?
        {
            return Ok(None);
        }
        let raw = zeroize::Zeroizing::new(
            fs::read_to_string(path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?,
        );
        let state: Self =
            serde_json::from_str(&raw).map_err(|e| format!("invalid {}: {e}", path.display()))?;
        Ok(Some(state))
    }

    pub fn load(data_dir: &Path) -> Result<Option<Self>, String> {
        Self::load_from_path(&Self::path_for(data_dir))
    }

    /// Read-only view of PQ vaults without mutating `pq_vault.json` or `ssp_vault.json`.
    /// Propagates parse/IO errors on either file instead of treating corruption as absence.
    pub fn load_readonly(data_dir: &Path) -> Result<Option<Self>, String> {
        Self::load_view(data_dir, None)
    }

    /// Reads an existing seed for backup without creating a sidecar or migrating SSP records.
    /// Callers must hold `pq_vault_lock` -> `ssp_vault_lock` -> `wallet`.
    pub fn load_for_backup_with_wallet(
        data_dir: &Path,
        wallet: &crate::wallet::Wallet,
    ) -> Result<Option<Self>, String> {
        wallet.require_unlocked_ref().map_err(|e| e.to_string())?;
        Self::load_view(data_dir, Some(wallet))
    }

    fn load_view(
        data_dir: &Path,
        backup_wallet: Option<&crate::wallet::Wallet>,
    ) -> Result<Option<Self>, String> {
        if let Some(mut existing) = Self::load(data_dir)? {
            if let Some(wallet) = backup_wallet {
                existing.unseal_with_wallet(wallet)?;
            }
            return Ok(Some(existing));
        }
        let Some(mut ssp) = crate::ssp::SspVaultState::load(data_dir)? else {
            return Ok(None);
        };
        if ssp.pq_vaults.is_empty() {
            return Ok(None);
        }
        if let Some(wallet) = backup_wallet {
            // Authenticate and decrypt in the original SSP domain before projecting the records.
            ssp.unseal_with_wallet(wallet)?;
            if !ssp.pq_vaults.iter().any(|v| v.derivation_index.is_some()) {
                return Err(
                    "These legacy Hash Vaults use independent keys and preimages. Back up the full wallet."
                        .to_string(),
                );
            }
        }
        Ok(Some(Self {
            version: 1,
            master_seed_hex: std::mem::take(&mut ssp.master_seed_hex),
            hd_fingerprint_hex: ssp.hd_fingerprint_hex.clone(),
            next_single_index: ssp.next_pq_single_index,
            next_multisig_index: ssp.next_pq_multisig_index,
            vaults: std::mem::take(&mut ssp.pq_vaults),
            spends: VaultSpends::new(),
            integrity_mac_hex: None,
        }))
    }

    /// Loads and unseals `pq_vault.json`, transparently migrating any legacy PQ vaults from
    /// `ssp_vault.json` while respecting wallet encryption on both files. Propagates
    /// corrupt/unreadable SSP file errors instead of treating them as an absent migration source.
    /// For non-mutating reads use `load_readonly` or `load_for_backup_with_wallet`.
    /// Callers must hold `pq_vault_lock` -> `ssp_vault_lock` -> `wallet`.
    pub fn load_or_migrate_with_wallet(
        data_dir: &Path,
        wallet: &crate::wallet::Wallet,
    ) -> Result<Option<Self>, String> {
        if let Some(mut existing) = Self::load(data_dir)? {
            existing.unseal_with_wallet(wallet)?;
            return Ok(Some(existing));
        }
        let Some(mut ssp) = crate::ssp::SspVaultState::load(data_dir)? else {
            return Ok(None);
        };
        if ssp.pq_vaults.is_empty() {
            return Ok(None);
        }
        if ssp.is_sealed() || wallet.is_encrypted() {
            ssp.unseal_with_wallet(wallet)?;
        }
        let has_det = ssp.pq_vaults.iter().any(|v| v.derivation_index.is_some());
        let mut store = if has_det {
            let seed = zeroize::Zeroizing::new(ssp.master_seed_bytes()?);
            let mut s = Self::from_seed_for_recovery(&seed)?;
            s.hd_fingerprint_hex = ssp.hd_fingerprint_hex.clone();
            s.next_single_index = std::mem::take(&mut ssp.next_pq_single_index);
            s.next_multisig_index = std::mem::take(&mut ssp.next_pq_multisig_index);
            s
        } else if let Some(hd_pq_seed) = wallet
            .derive_hd_pq_master_seed()
            .map_err(|e| e.to_string())?
        {
            let mut s = Self::from_seed(hd_pq_seed.as_ref())?;
            s.hd_fingerprint_hex = wallet.hd_fingerprint_hex();
            s
        } else {
            // Pre-HD wallets with only random records have no derivation seed.
            // The v1 file requires one. Keep the SSP pairing seed out of this backup.
            let seed = crate::crypto_rng::random_array::<32>()?;
            Self::from_seed(seed.as_ref())?
        };
        store.vaults = std::mem::take(&mut ssp.pq_vaults);
        store.save_with_wallet(data_dir, wallet)?;
        ssp.save_with_wallet(data_dir, wallet)?;
        Ok(Some(store))
    }

    pub fn is_sealed(&self) -> bool {
        self.master_seed_hex.starts_with("enc:v1:")
            || self
                .vaults
                .iter()
                .any(|v| v.preimages_hex.iter().any(|p| p.starts_with("enc:v1:")))
    }

    pub fn has_unsealed_secrets(&self) -> bool {
        !self.master_seed_hex.starts_with("enc:v1:")
            || self
                .vaults
                .iter()
                .any(|v| v.preimages_hex.iter().any(|p| !p.starts_with("enc:v1:")))
    }

    pub fn seal_with_wallet(&mut self, wallet: &crate::wallet::Wallet) -> Result<(), String> {
        if !wallet.is_encrypted() {
            self.integrity_mac_hex = None;
            return Ok(());
        }
        if !self.master_seed_hex.starts_with("enc:v1:") {
            if let Some(ct) = wallet
                .seal_external_secret(PQ_VAULT_SEAL_AAD, self.master_seed_hex.as_bytes())
                .map_err(|e| e.to_string())?
            {
                self.master_seed_hex.zeroize();
                self.master_seed_hex = ct;
            }
        }
        for vault in &mut self.vaults {
            for pre in &mut vault.preimages_hex {
                if !pre.starts_with("enc:v1:") {
                    if let Some(ct) = wallet
                        .seal_external_secret(PQ_VAULT_SEAL_AAD, pre.as_bytes())
                        .map_err(|e| e.to_string())?
                    {
                        pre.zeroize();
                        *pre = ct;
                    }
                }
            }
        }
        let payload = self.canonical_mac_payload()?;
        if let Some(mac) = wallet
            .compute_sidecar_mac(PQ_VAULT_MAC_DOMAIN, &payload)
            .map_err(|e| e.to_string())?
        {
            self.integrity_mac_hex = Some(crate::ssp::hex_encode(&mac));
        }
        Ok(())
    }

    pub fn seal_secrets_with_key(
        &mut self,
        network: Network,
        key: &[u8; 32],
    ) -> Result<(), String> {
        if !self.master_seed_hex.starts_with("enc:v1:") {
            let ct = crate::wallet::Wallet::seal_secret_with_key(
                network,
                key,
                PQ_VAULT_SEAL_AAD,
                self.master_seed_hex.as_bytes(),
            )
            .map_err(|e| e.to_string())?;
            self.master_seed_hex.zeroize();
            self.master_seed_hex = ct;
        }
        for vault in &mut self.vaults {
            for pre in &mut vault.preimages_hex {
                if !pre.starts_with("enc:v1:") {
                    let ct = crate::wallet::Wallet::seal_secret_with_key(
                        network,
                        key,
                        PQ_VAULT_SEAL_AAD,
                        pre.as_bytes(),
                    )
                    .map_err(|e| e.to_string())?;
                    pre.zeroize();
                    *pre = ct;
                }
            }
        }
        let payload = self.canonical_mac_payload()?;
        let mac = crate::wallet::Wallet::compute_sidecar_mac_with_key(
            network,
            key,
            PQ_VAULT_MAC_DOMAIN,
            &payload,
        );
        self.integrity_mac_hex = Some(crate::ssp::hex_encode(&mac));
        Ok(())
    }

    pub fn unseal_secrets_with_key(
        &mut self,
        network: Network,
        key: &[u8; 32],
    ) -> Result<(), String> {
        if self.integrity_mac_hex.is_some() {
            let payload = self.canonical_mac_payload()?;
            let expected = crate::wallet::Wallet::compute_sidecar_mac_with_key(
                network,
                key,
                PQ_VAULT_MAC_DOMAIN,
                &payload,
            );
            self.verify_integrity_mac_bytes(expected, false)?;
        }
        if self.master_seed_hex.starts_with("enc:v1:") {
            let pt = crate::wallet::Wallet::unseal_secret_with_key(
                network,
                key,
                PQ_VAULT_SEAL_AAD,
                &self.master_seed_hex,
            )
            .map_err(|e| e.to_string())?;
            self.master_seed_hex = String::from_utf8(pt).map_err(|err| {
                err.into_bytes().zeroize();
                "invalid utf8 in sealed pq seed".to_string()
            })?;
        }
        for vault in &mut self.vaults {
            for pre in &mut vault.preimages_hex {
                if pre.starts_with("enc:v1:") {
                    let pt = crate::wallet::Wallet::unseal_secret_with_key(
                        network,
                        key,
                        PQ_VAULT_SEAL_AAD,
                        pre,
                    )
                    .map_err(|e| e.to_string())?;
                    *pre = String::from_utf8(pt).map_err(|err| {
                        err.into_bytes().zeroize();
                        "invalid utf8 in sealed pq preimage".to_string()
                    })?;
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn verify_integrity_mac_with_wallet(
        &self,
        wallet: &crate::wallet::Wallet,
    ) -> Result<(), String> {
        let payload = self.canonical_mac_payload()?;
        let expected = wallet
            .compute_sidecar_mac(PQ_VAULT_MAC_DOMAIN, &payload)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "wallet is locked".to_string())?;
        self.verify_integrity_mac_bytes(expected, true)
    }

    pub fn unseal_with_wallet(&mut self, wallet: &crate::wallet::Wallet) -> Result<(), String> {
        if wallet.is_encrypted() {
            if wallet.sidecars_sealed() && self.has_unsealed_secrets() {
                return Err(
                    "pq_vault.json contains unsealed plaintext secrets while wallet is sealed; possible downgrade or tampering"
                        .to_string(),
                );
            }
            if self.integrity_mac_hex.is_some() || wallet.sidecars_sealed() {
                let payload = self.canonical_mac_payload()?;
                let expected = wallet
                    .compute_sidecar_mac(PQ_VAULT_MAC_DOMAIN, &payload)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "wallet is locked".to_string())?;
                self.verify_integrity_mac_bytes(expected, wallet.sidecars_sealed())?;
            }
        }
        if !self.is_sealed() {
            self.integrity_mac_hex = None;
            return Ok(());
        }
        if self.master_seed_hex.starts_with("enc:v1:") {
            let pt = wallet
                .unseal_external_secret(PQ_VAULT_SEAL_AAD, &self.master_seed_hex)
                .map_err(|e| e.to_string())?;
            self.master_seed_hex = String::from_utf8(pt).map_err(|err| {
                err.into_bytes().zeroize();
                "invalid utf8 in sealed pq seed".to_string()
            })?;
        }
        for vault in &mut self.vaults {
            for pre in &mut vault.preimages_hex {
                if pre.starts_with("enc:v1:") {
                    let pt = wallet
                        .unseal_external_secret(PQ_VAULT_SEAL_AAD, pre)
                        .map_err(|e| e.to_string())?;
                    *pre = String::from_utf8(pt).map_err(|err| {
                        err.into_bytes().zeroize();
                        "invalid utf8 in sealed pq preimage".to_string()
                    })?;
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn save_with_wallet(
        &self,
        data_dir: &Path,
        wallet: &crate::wallet::Wallet,
    ) -> Result<(), String> {
        if !wallet.is_encrypted() {
            return self.save(data_dir);
        }
        let mut sealed = self.clone();
        sealed.seal_with_wallet(wallet)?;
        sealed.save(data_dir)
    }

    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        fs::create_dir_all(data_dir)
            .map_err(|e| format!("failed to create {}: {e}", data_dir.display()))?;
        let path = Self::path_for(data_dir);
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize pq vault: {e}"))?;
        crate::wallet::write_private_file_atomic(&path, json.as_bytes())
            .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
        Ok(())
    }

    pub fn derive_signing_key_for_pubkey(
        &self,
        pubkey_bytes: &[u8; 33],
        network: Network,
        hint: Option<&crate::ssp::PqVaultRecord>,
    ) -> Option<SecretKey> {
        let mut seed = self.master_seed_bytes().ok()?;
        let secp = crate::crypto_rng::randomized_secp();
        let try_record = |seed: &[u8], rec: &crate::ssp::PqVaultRecord| -> Option<SecretKey> {
            let idx = rec.derivation_index?;
            if rec.kind == "pq_2of2_multisig" {
                let (_, [sk0, sk1]) = derive_pq_multisig_vault(seed, idx, network).ok()?;
                if PublicKey::from_secret_key(secp, &sk0).serialize() == *pubkey_bytes {
                    return Some(sk0);
                }
                if PublicKey::from_secret_key(secp, &sk1).serialize() == *pubkey_bytes {
                    return Some(sk1);
                }
                None
            } else {
                let (_, sk) = derive_pq_single_vault(seed, idx, network).ok()?;
                if PublicKey::from_secret_key(secp, &sk).serialize() == *pubkey_bytes {
                    Some(sk)
                } else {
                    None
                }
            }
        };

        if let Some(rec) = hint {
            if let Some(sk) = try_record(&seed, rec) {
                seed.zeroize();
                return Some(sk);
            }
        }
        let target_hex = crate::ssp::hex_encode(pubkey_bytes);
        for rec in &self.vaults {
            if rec.derivation_index.is_some() && rec.pubkeys_hex.iter().any(|p| p == &target_hex) {
                if let Some(sk) = try_record(&seed, rec) {
                    seed.zeroize();
                    return Some(sk);
                }
            }
        }
        seed.zeroize();
        None
    }
}

// Recreate historical stores for wallet, recovery and sweep tests only.
#[cfg(test)]
impl PqVaultStore {
    pub fn generate_new() -> Result<Self, String> {
        let seed = crate::crypto_rng::random_array::<32>()?;
        Self::from_seed(seed.as_ref())
    }

    pub fn load_or_create(data_dir: &Path) -> Result<Self, String> {
        if let Some(existing) = Self::load(data_dir)? {
            return Ok(existing);
        }
        let fresh = Self::generate_new()?;
        fresh.save(data_dir)?;
        Ok(fresh)
    }

    pub fn load_or_create_with_wallet(
        data_dir: &Path,
        wallet: &crate::wallet::Wallet,
    ) -> Result<Self, String> {
        if let Some(existing) = Self::load_or_migrate_with_wallet(data_dir, wallet)? {
            return Ok(existing);
        }
        let fresh = if let Some(hd_pq_seed) = wallet
            .derive_hd_pq_master_seed()
            .map_err(|e| e.to_string())?
        {
            let mut store = Self::from_seed(hd_pq_seed.as_ref())?;
            store.hd_fingerprint_hex = wallet.hd_fingerprint_hex();
            store
        } else {
            Self::generate_new()?
        };
        fresh.save_with_wallet(data_dir, wallet)?;
        Ok(fresh)
    }

    pub fn allocate_deterministic_single(
        &mut self,
        network: Network,
        created_at: u64,
    ) -> Result<(PqVaultSpec, crate::ssp::PqVaultRecord), String> {
        let seed = zeroize::Zeroizing::new(self.master_seed_bytes()?);
        let idx = self.next_single_index;
        let (spec, _) = derive_pq_single_vault(&seed, idx, network)?;
        self.next_single_index = idx.saturating_add(1);
        let rec = crate::ssp::PqVaultRecord {
            kind: "pq_1of1".to_string(),
            address: spec.address.clone(),
            redeem_script_hex: crate::ssp::hex_encode(&spec.redeem_script),
            commits_hex: vec![crate::ssp::hex_encode(&spec.commit_hash)],
            pubkeys_hex: vec![crate::ssp::hex_encode(&spec.pubkey)],
            preimages_hex: vec![crate::ssp::hex_encode(&spec.preimage)],
            created_at,
            archived: false,
            spent_txid: None,
            pending_spend_txid: None,
            derivation_index: Some(idx),
        };
        self.vaults.retain(|v| v.address != rec.address);
        self.vaults.push(rec.clone());
        Ok((spec, rec))
    }

    pub fn allocate_deterministic_multisig(
        &mut self,
        network: Network,
        created_at: u64,
    ) -> Result<(PqMultisigVaultSpec, crate::ssp::PqVaultRecord), String> {
        let seed = zeroize::Zeroizing::new(self.master_seed_bytes()?);
        let idx = self.next_multisig_index;
        let (spec, _) = derive_pq_multisig_vault(&seed, idx, network)?;
        self.next_multisig_index = idx.saturating_add(1);
        let rec = crate::ssp::PqVaultRecord {
            kind: "pq_2of2_multisig".to_string(),
            address: spec.address.clone(),
            redeem_script_hex: crate::ssp::hex_encode(&spec.redeem_script),
            commits_hex: spec
                .commits_sorted
                .iter()
                .map(|c| crate::ssp::hex_encode(c))
                .collect(),
            pubkeys_hex: spec
                .pubkeys_sorted
                .iter()
                .map(|pk| crate::ssp::hex_encode(pk))
                .collect(),
            preimages_hex: spec
                .preimages_sorted
                .iter()
                .map(|p| crate::ssp::hex_encode(p))
                .collect(),
            created_at,
            archived: false,
            spent_txid: None,
            pending_spend_txid: None,
            derivation_index: Some(idx),
        };
        self.vaults.retain(|v| v.address != rec.address);
        self.vaults.push(rec.clone());
        Ok((spec, rec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_wallet_and_ssp_reads_do_not_create_a_hash_vault() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let wallet = crate::wallet::Wallet::load_or_create(dir, Network::Regtest).unwrap();
        let check_absent = || {
            assert!(PqVaultStore::load_readonly(dir).unwrap().is_none());
            assert!(PqVaultStore::load_for_backup_with_wallet(dir, &wallet)
                .unwrap()
                .is_none());
            assert!(PqVaultStore::load_or_migrate_with_wallet(dir, &wallet)
                .unwrap()
                .is_none());
            assert!(!PqVaultStore::path_for(dir).exists());
        };
        check_absent();
        crate::ssp::SspVaultState::load_or_create_with_wallet(dir, None, &wallet).unwrap();
        check_absent();
    }

    #[test]
    fn deterministic_ssp_migration_preserves_both_derivation_paths() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let network = Network::Regtest;
        let mut wallet = crate::wallet::Wallet::load_or_create(dir, network).unwrap();
        wallet.encryptwallet("legacy-test-passphrase-123").unwrap();
        wallet
            .walletpassphrase("legacy-test-passphrase-123", 60)
            .unwrap();
        let seed = [0x45; 32];
        let mut ssp = crate::ssp::SspVaultState::from_seed(&seed, None).unwrap();
        let mut legacy = PqVaultStore::from_seed(&seed).unwrap();
        legacy.next_single_index = 3;
        legacy.next_multisig_index = 7;
        let (single, _) = legacy.allocate_deterministic_single(network, 1).unwrap();
        let (multi, _) = legacy.allocate_deterministic_multisig(network, 2).unwrap();
        ssp.next_pq_single_index = legacy.next_single_index;
        ssp.next_pq_multisig_index = legacy.next_multisig_index;
        ssp.pq_vaults = std::mem::take(&mut legacy.vaults);
        ssp.save_with_wallet(dir, &wallet).unwrap();

        let view = PqVaultStore::load_readonly(dir).unwrap().unwrap();
        assert_eq!(view.vaults.len(), 2);
        assert!(view.is_sealed());
        let backup = PqVaultStore::load_for_backup_with_wallet(dir, &wallet)
            .unwrap()
            .unwrap();
        assert!(backup.master_seed_hex == legacy.master_seed_hex);
        assert_eq!(backup.vaults.len(), 2);
        assert!(!PqVaultStore::path_for(dir).exists());
        PqVaultStore::load_or_migrate_with_wallet(dir, &wallet)
            .unwrap()
            .unwrap();
        let saved = PqVaultStore::load_for_backup_with_wallet(dir, &wallet)
            .unwrap()
            .unwrap();
        assert_eq!(saved.next_single_index, 4);
        assert_eq!(saved.next_multisig_index, 8);
        assert_eq!(saved.vaults[0].address, single.address);
        assert_eq!(saved.vaults[1].address, multi.address);
        for key in [
            &single.pubkey,
            &multi.pubkeys_sorted[0],
            &multi.pubkeys_sorted[1],
        ] {
            assert!(saved
                .derive_signing_key_for_pubkey(key, network, None)
                .is_some());
        }
        let after = crate::ssp::SspVaultState::load_unsealed_with_wallet(dir, &wallet)
            .unwrap()
            .unwrap();
        assert!(after.master_seed_hex == ssp.master_seed_hex);
        assert!(after.pq_vaults.is_empty());
        assert_eq!(
            (after.next_pq_single_index, after.next_pq_multisig_index),
            (0, 0)
        );
    }

    #[test]
    fn pq_vault_store_migrates_legacy_records_from_ssp_with_independent_seed() {
        let dir =
            std::env::temp_dir().join(format!("fluxd-pq-migrate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut wallet = crate::wallet::Wallet::load_or_create(&dir, Network::Mainnet).unwrap();
        wallet.clear_hd_seed_for_legacy_test();
        let mut ssp = crate::ssp::SspVaultState::generate_new(None).unwrap();
        ssp.pq_vaults.push(crate::ssp::PqVaultRecord {
            kind: "pq_1of1".to_string(),
            address: "t3LegacyTestAddr".to_string(),
            redeem_script_hex: "00".to_string(),
            commits_hex: vec!["11".repeat(32)],
            pubkeys_hex: vec!["02".to_string() + &"22".repeat(32)],
            preimages_hex: vec!["33".repeat(32)],
            created_at: 123,
            archived: false,
            spent_txid: None,
            pending_spend_txid: None,
            derivation_index: None,
        });
        ssp.save(&dir).unwrap();

        let pq = PqVaultStore::load_or_migrate_with_wallet(&dir, &wallet)
            .unwrap()
            .expect("migrated pq store");
        assert!(
            pq.master_seed_hex != ssp.master_seed_hex,
            "migrated legacy hash vaults must get an independent hash vault master seed"
        );
        assert_eq!(pq.vaults.len(), 1);
        assert_eq!(pq.vaults[0].address, "t3LegacyTestAddr");
        assert_eq!(pq.backup_words().unwrap().len(), 24);
        assert!(PqVaultStore::path_for(&dir).exists());

        // ssp_vault.json should now have empty pq_vaults
        let ssp_after = crate::ssp::SspVaultState::load(&dir).unwrap().unwrap();
        assert!(ssp_after.pq_vaults.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_12_word_and_16_byte_hex_pq_seeds_recover_identical_addresses() {
        // Standard 12-word BIP-39 vector (128-bit all-zero entropy)
        let mnemonic_12 = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let seed_from_words = parse_pq_seed_input(mnemonic_12).expect("12-word BIP-39 accepted");
        assert_eq!(seed_from_words, vec![0u8; 16]);

        let seed_from_hex = parse_pq_seed_input(&"00".repeat(16)).expect("16-byte hex accepted");
        assert_eq!(seed_from_hex, seed_from_words);

        let store = PqVaultStore::from_seed_for_recovery(&seed_from_words).expect("recover store");
        let (derived_direct, _) =
            derive_pq_single_vault(&seed_from_words, 0, Network::Mainnet).expect("direct derive");
        let mut store_copy = store.clone();
        let (derived_store, _) = store_copy
            .allocate_deterministic_single(Network::Mainnet, 0)
            .expect("store derive");
        assert_eq!(derived_direct.address, derived_store.address);

        assert_eq!(store.backup_words().unwrap().join(" "), mnemonic_12);
    }

    #[test]
    fn corrupt_ssp_vault_blocks_fresh_pq_seed_creation_on_migration() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-pq-corrupt-ssp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let ssp_path = crate::ssp::SspVaultState::path_for(&dir);
        fs::write(&ssp_path, b"{not-valid-json").unwrap();

        assert!(
            PqVaultStore::load_readonly(&dir).is_err(),
            "corrupt ssp_vault.json must propagate error in load_readonly"
        );
        let wallet = crate::wallet::Wallet::load_or_create(&dir, Network::Mainnet).unwrap();
        assert!(
            PqVaultStore::load_or_migrate_with_wallet(&dir, &wallet).is_err(),
            "corrupt ssp_vault.json must block migration instead of returning None"
        );
        assert!(
            !PqVaultStore::path_for(&dir).exists(),
            "corrupt ssp_vault.json must not cause fresh pq_vault.json creation"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypted_legacy_ssp_pq_preimages_migrate_cleanly_to_sealed_pq_vault() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-pq-sealed-legacy-migrate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut wallet = crate::wallet::Wallet::load_or_create(&dir, Network::Mainnet).unwrap();
        let preimage_plain = "77".repeat(32);
        let mut ssp = crate::ssp::SspVaultState::generate_new(None).unwrap();
        ssp.pq_vaults.push(crate::ssp::PqVaultRecord {
            kind: "pq_1of1".to_string(),
            address: "t3SealedLegacyAddr".to_string(),
            redeem_script_hex: "00".to_string(),
            commits_hex: vec!["11".repeat(32)],
            pubkeys_hex: vec!["02".to_string() + &"22".repeat(32)],
            preimages_hex: vec![preimage_plain.clone()],
            created_at: 456,
            archived: false,
            spent_txid: None,
            pending_spend_txid: None,
            derivation_index: None,
        });
        ssp.save(&dir).unwrap();

        wallet
            .encryptwallet("strong-test-passphrase-1234")
            .expect("encrypt wallet and seal ssp legacy pq preimages");

        let on_disk_ssp = crate::ssp::SspVaultState::load(&dir)
            .unwrap()
            .expect("ssp on disk");
        assert!(on_disk_ssp.master_seed_hex.starts_with("enc:v1:"));
        assert!(on_disk_ssp.pq_vaults[0].preimages_hex[0].starts_with("enc:v1:"));
        assert_ne!(on_disk_ssp.pq_vaults[0].preimages_hex[0], preimage_plain);
        assert!(PqVaultStore::load_readonly(&dir)
            .unwrap()
            .unwrap()
            .is_sealed());
        assert!(PqVaultStore::load_or_migrate_with_wallet(&dir, &wallet).is_err());
        assert!(PqVaultStore::load_for_backup_with_wallet(&dir, &wallet).is_err());
        assert!(!PqVaultStore::path_for(&dir).exists());

        wallet
            .walletpassphrase("strong-test-passphrase-1234", 60)
            .expect("unlock wallet");

        // Random records cannot be recovered from the SSP pairing seed.
        let err = PqVaultStore::load_for_backup_with_wallet(&dir, &wallet).unwrap_err();
        assert!(err.contains("full wallet"));
        assert!(!PqVaultStore::path_for(&dir).exists());
        let migrated = PqVaultStore::load_or_migrate_with_wallet(&dir, &wallet)
            .unwrap()
            .expect("migrate sealed legacy pq vault");
        assert_eq!(migrated.vaults.len(), 1);
        assert_eq!(
            migrated.vaults[0].preimages_hex,
            vec![preimage_plain.clone()]
        );

        let on_disk_pq = PqVaultStore::load(&dir).unwrap().expect("pq on disk");
        assert!(on_disk_pq.master_seed_hex.starts_with("enc:v1:"));
        assert!(on_disk_pq.vaults[0].preimages_hex[0].starts_with("enc:v1:"));
        assert_ne!(on_disk_pq.vaults[0].preimages_hex[0], preimage_plain);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pq_vault_derives_from_hd_seed_by_default_and_blocks_m1_tamper_and_downgrade() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-pq-m1-hd-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let mut wallet = crate::wallet::Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        wallet
            .encryptwallet("strong-pq-m1-passphrase-1")
            .expect("encryptwallet");
        wallet
            .walletpassphrase("strong-pq-m1-passphrase-1", 60)
            .expect("unlock");

        // Recreate an HD-derived legacy store and verify its backup.
        let expected_hd_pq = wallet.derive_hd_pq_master_seed().unwrap().unwrap();
        PqVaultStore::load_or_create_with_wallet(&dir, &wallet).expect("legacy fixture");
        let store = PqVaultStore::load_for_backup_with_wallet(&dir, &wallet)
            .unwrap()
            .unwrap();
        assert!(store.master_seed_hex == crate::ssp::hex_encode(&*expected_hd_pq));

        // On-disk copy must have integrity_mac_hex set.
        let mut on_disk = PqVaultStore::load(&dir).unwrap().unwrap();
        assert!(on_disk.integrity_mac_hex.is_some());

        // M1 tamper: mutating public metadata without updating MAC must fail unseal.
        on_disk.next_single_index = 999;
        assert!(on_disk.unseal_with_wallet(&wallet).is_err());

        // M1 MAC strip: removing integrity_mac_hex on a sealed wallet must fail unseal.
        let mut stripped = PqVaultStore::load(&dir).unwrap().unwrap();
        stripped.integrity_mac_hex = None;
        assert!(stripped.unseal_with_wallet(&wallet).is_err());

        // M1 plaintext downgrade: replacing file with an attacker plaintext seed must fail.
        let attacker = PqVaultStore::generate_new().unwrap();
        attacker.save(&dir).unwrap();
        assert!(PqVaultStore::load_for_backup_with_wallet(&dir, &wallet).is_err());
        assert!(PqVaultStore::load_or_migrate_with_wallet(&dir, &wallet).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
