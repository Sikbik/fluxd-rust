//! Short-lived authorization for a single local address. No RPC or background
//! operation should observe a wallet unlock caused by viewing a key.
use super::*;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const LIFETIME: Duration = Duration::from_secs(30);

/// Holds just the selected key until the dialog exits. Never hold a passphrase,
/// seed, or wallet encryption key for the duration of a reveal.
pub(crate) struct AddressExport {
    wallet: Weak<Mutex<Wallet>>,
    generation: u64,
    salt: [u8; WALLET_ENCRYPTION_SALT_BYTES],
    was_locked: bool,
    deadline: Instant,
    key: Zeroizing<String>,
}

impl AddressExport {
    pub(crate) fn authorize(
        wallet: &Arc<Mutex<Wallet>>,
        network: Network,
        address: &str,
        shielded: bool,
        passphrase: &str,
    ) -> Result<Self, WalletError> {
        let _pq = crate::pq_vault::pq_vault_lock()
            .lock()
            .map_err(|_| WalletError::WalletLocked)?;
        let _ssp = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| WalletError::WalletLocked)?;
        let mut guard = wallet.lock().map_err(|_| WalletError::WalletLocked)?;
        if guard.network != network || guard.integrity_alert.is_some() || !guard.is_encrypted() {
            return Err(WalletError::WalletLocked);
        }
        guard.lock_if_expired();
        let was_locked = !guard.is_unlocked_in_memory();
        let key = if was_locked {
            // Keep all three locks across the ordinary sidecar-checked unlock,
            // key lookup and relock. Relock on *every* result before propagating
            // any error. Other callers can only ever see the locked wallet.
            let result = guard
                .walletpassphrase(passphrase, LIFETIME.as_secs())
                .and_then(|_| guard.export_address_key(address, shielded));
            guard.walletlock()?;
            result?
        } else {
            guard.confirm_export_passphrase(passphrase)?;
            guard.export_address_key(address, shielded)?
        };
        let encrypted = guard
            .encrypted_secrets
            .as_ref()
            .ok_or(WalletError::WalletNotEncrypted)?;
        Ok(Self {
            wallet: Arc::downgrade(wallet),
            generation: guard.unlock_generation(),
            salt: encrypted.kdf.salt,
            was_locked,
            deadline: Instant::now() + LIFETIME,
            key,
        })
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(crate) fn valid(&self, network: Network) -> bool {
        let Some(wallet) = self.wallet.upgrade() else {
            return false;
        };
        let Ok(guard) = wallet.try_lock() else {
            return false;
        };
        // Rewrapping the same wallet encryption key changes the salt without
        // necessarily changing the unlock generation. Revoke for either change.
        guard.network == network
            && guard.integrity_alert.is_none()
            && guard.unlock_generation() == self.generation
            && guard
                .encrypted_secrets
                .as_ref()
                .is_some_and(|e| e.kdf.salt == self.salt)
            && if self.was_locked {
                !guard.is_unlocked_in_memory()
            } else {
                guard.require_unlocked_ref().is_ok()
            }
            && Instant::now() < self.deadline
    }

    pub(crate) fn with_key(&self, network: Network, consume: impl FnOnce(&str)) -> bool {
        if !self.valid(network) {
            return false;
        }
        // The wallet mutex must not be held across clipboard or terminal I/O.
        consume(&self.key);
        true
    }
}

impl Wallet {
    fn export_address_key(
        &self,
        address: &str,
        shielded: bool,
    ) -> Result<Zeroizing<String>, WalletError> {
        if self.integrity_alert.is_some() {
            return Err(WalletError::WalletLocked);
        }
        let key = if shielded {
            self.export_sapling_key(address)?
        } else {
            Zeroizing::new(
                self.dump_wif_for_address(address)?
                    .ok_or(WalletError::InvalidSecretKey)?,
            )
        };
        self.require_unlocked_ref()?;
        Ok(key)
    }

    /// Prove knowledge of the current passphrase without extending an existing
    /// unlock, rotating its generation, or invalidating the relock timer.
    fn confirm_export_passphrase(&self, passphrase: &str) -> Result<(), WalletError> {
        self.require_unlocked_ref()?;
        let encrypted = self
            .encrypted_secrets
            .as_ref()
            .ok_or(WalletError::WalletNotEncrypted)?;
        let kek = derive_wallet_key(passphrase, &encrypted.kdf)?;
        let candidate = match encrypted.wrapped_dek.as_ref() {
            Some(wrapped) => unwrap_wallet_dek(self.network, &kek, wrapped)?,
            None => kek,
        };
        let current = self
            .unlocked_key
            .as_ref()
            .ok_or(WalletError::WalletLocked)?;
        if !ct_eq_32(current, &candidate) {
            return Err(WalletError::IncorrectPassphrase);
        }
        self.require_unlocked_ref()
    }

    fn export_sapling_key(&self, address: &str) -> Result<Zeroizing<String>, WalletError> {
        self.require_unlocked_ref()?;
        let invalid = WalletError::InvalidData("invalid Sapling address");
        let checked = CheckedHrpstring::new::<Bech32>(address).map_err(|_| invalid)?;
        if checked.hrp().as_str() != sapling_address_hrp(self.network) {
            return Err(WalletError::InvalidData("wrong Sapling network"));
        }
        let bytes: [u8; 43] = checked
            .byte_iter()
            .collect::<Vec<_>>()
            .try_into()
            .map_err(|_| WalletError::InvalidData("invalid Sapling address length"))?;
        let key = Zeroizing::new(
            self.sapling_extsk_for_address(&bytes)?
                .ok_or(WalletError::InvalidData("no Sapling spending key"))?,
        );
        let hrp = Hrp::parse(sapling_extsk_hrp(self.network))
            .map_err(|_| WalletError::InvalidData("invalid Sapling key prefix"))?;
        bech32::encode::<Bech32>(hrp, key.as_slice())
            .map(Zeroizing::new)
            .map_err(|_| WalletError::InvalidData("cannot encode Sapling key"))
    }
}
