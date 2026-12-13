//! Wallet operations shared by the JSON RPCs and local timelock dialogs.
//! Reviews carry public data only. Generate secrets only on confirmation.
use super::*;
use crate::pq_timelock::{
    BranchRecoveryBackup, PqTimelockVaultKind as Kind, PqTimelockVaultRecord, PqTimelockVaultStore,
};
use zeroize::Zeroizing;
mod kit;
mod spend;
#[cfg(test)]
mod tests;
pub(crate) use kit::Import;
pub(super) use spend::{plan_sweep, Overrides, MAX_TIMELOCK_SWEEP_FEE_ZAT};
pub(crate) use spend::{SweepPlan, Withdrawal};

pub(crate) struct Creation {
    pub(super) kind: Kind,
    pub(crate) locktime: u32,
    pub(super) height: u32,
    pub(super) header_height: Option<i32>,
    pub(super) external_key: Option<[u8; 33]>,
    pub(super) commitment: Option<Hash256>,
    pub(super) label: Option<String>,
}

/// Recheck the target directory on confirmation. An unmounted drive can
/// leave an ordinary directory behind at exactly the same path.
#[derive(PartialEq)]
pub(crate) struct BackupFolder {
    pub(crate) path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl BackupFolder {
    pub(crate) fn open(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("Enter the full path to an existing offline backup folder.".into());
        }
        let unavailable =
            |_| "Backup folder unavailable. Choose an existing directory.".to_string();
        let meta = fs::symlink_metadata(path).map_err(unavailable)?;
        if !meta.is_dir() {
            return Err("Select a directory, without a symbolic link.".into());
        }
        let path = path.canonicalize().map_err(unavailable)?;
        if path
            .to_str()
            .is_none_or(|s| s.chars().any(crate::p2p::is_unsafe_terminal_char))
        {
            return Err("Choose a backup path that can be displayed safely.".into());
        }
        Ok(Self {
            path,
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (meta.dev(), meta.ino())
            },
        })
    }

    fn write(
        &self,
        wallet: &Wallet,
        owner: &BranchRecoveryBackup,
        other: &impl serde::Serialize,
    ) -> Result<(), String> {
        if &Self::open(&self.path)? != self {
            return Err("Backup folder changed. Review the new destination.".into());
        }
        let dir = self.path.join(&owner.vault_address);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir).map_err(|_| {
            "Cannot create private recovery folder. Check the drive and permissions."
        })?;
        let (first, second) = if owner.branch == "owner" {
            ("owner.json", "heir.json")
        } else {
            ("hot.json", "emergency.json")
        };
        let save = |name: &str, bytes: Zeroizing<Vec<u8>>| {
            // A slow drive can outlast the unlock window between kit writes.
            wallet
                .require_unlocked_ref()
                .map_err(|_| std::io::Error::other("wallet locked"))?;
            crate::wallet::write_private_file_new_in_existing_dir(&dir.join(name), &bytes)
        };
        let result = (|| -> std::io::Result<()> {
            crate::private_file::sync_parent_dir(&dir)?;
            save(first, Zeroizing::new(serde_json::to_vec_pretty(owner)?))?;
            save(second, Zeroizing::new(serde_json::to_vec_pretty(other)?))
        })();
        if result.is_err() {
            // This subdirectory was created exclusively for this new address.
            for name in [first, second] {
                let _ = fs::remove_file(dir.join(name));
            }
            let _ = fs::remove_dir(&dir);
            return Err(if wallet.require_unlocked_ref().is_err() {
                "Wallet locked during backup. Unlock it and create the vault again."
            } else {
                "Recovery kit write failed. Vault not saved. Check offline storage."
            }
            .into());
        }
        Ok(())
    }
}

pub(crate) fn review_creation<S: fluxd_storage::KeyValueStore>(
    chainstate: &ChainState<S>,
    chain_params: &ChainParams,
    kind: Kind,
    when: u32,
    key: &str,
    commitment: &str,
    label: &str,
) -> Result<Creation, String> {
    if kind == Kind::Clawback && key.is_empty() {
        return Err("An external emergency public key is required. Use an offline key.".into());
    }
    let params = [json!(when), json!(key), json!(commitment), json!(label)];
    match kind {
        Kind::Inheritance => prepare_inheritance(chainstate, &params, chain_params),
        Kind::Clawback => prepare_clawback(chainstate, &params, chain_params),
    }
    .map_err(|err| err.message)
}

impl Creation {
    pub(crate) fn save(
        self,
        wallet: &Mutex<Wallet>,
        chain_params: &ChainParams,
        backup: &BackupFolder,
    ) -> Result<String, String> {
        let result = match self.kind {
            Kind::Inheritance => create_inheritance(wallet, chain_params, self, Some(backup)),
            Kind::Clawback => create_clawback(wallet, chain_params, self, Some(backup)),
        }
        .map_err(|err| err.message)?;
        result["address"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "Check the vault list. The saved address was unavailable.".into())
    }
}

pub(super) fn save_created(
    wallet: &Mutex<Wallet>,
    record: PqTimelockVaultRecord,
    script: &[u8],
    folder: Option<&BackupFolder>,
    owner: &BranchRecoveryBackup,
    other: &impl serde::Serialize,
) -> Result<(), RpcError> {
    let _pq_lock = crate::pq_vault::pq_vault_lock()
        .lock()
        .map_err(|_| RpcError::new(RPC_INTERNAL_ERROR, "pq vault lock poisoned"))?;
    let mut guard = wallet
        .lock()
        .map_err(|_| RpcError::new(RPC_INTERNAL_ERROR, "wallet lock poisoned"))?;
    guard.require_unlocked_mut().map_err(map_wallet_error)?;
    let data_dir = guard.data_dir();
    let mut store = PqTimelockVaultStore::load_or_create_with_wallet(&data_dir, &guard)
        .map_err(|err| RpcError::new(RPC_INTERNAL_ERROR, err))?;
    if let Some(folder) = folder {
        // In particular, the emergency preimage is never kept by the hot wallet.
        folder
            .write(&guard, owner, other)
            .map_err(|err| RpcError::new(RPC_WALLET_ERROR, err))?;
    }
    store.vaults.retain(|v| v.address != record.address);
    store.vaults.push(record);
    store
        .save_with_wallet(&data_dir, &guard)
        .map_err(|err| RpcError::new(RPC_INTERNAL_ERROR, err))?;
    let _ = guard.import_redeem_script(script.to_vec());
    Ok(())
}
