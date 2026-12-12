//! 2-of-2 Mobile Multisig (SSP-Compatible) & BIP 32/48 Engine.
//!
//! Independent clean-room Rust implementation wire-compatible with the SSP Key / SSP Relay
//! protocol (not affiliated with or endorsed by InFlux Technologies Limited):
//! - Standard BIP 32 hierarchical deterministic key derivation (`xprv`/`xpub`, `0x0488ADE4`/`0x0488B21E`)
//! - BIP 48 identity chain (`m/48'/0'/0'/2'`, `btc` P2WSH `wkIdentity` at `/10/0`, single-sig P2PKH `walletIdentity`)
//! - BIP 48 Flux chain (`m/48'/19167'/0'/0'`, lexicographically sorted 2-of-2 P2SH `t3...` at `/0/{idx}` and `/1/{idx}`)
//! - Compatible QR payloads (`btc:<xpub>`, `flux:<xpub>`, `flux:0-0:<partial_tx_hex>`)
//! - Compatible RA-4 Bitcoin signed-message relay authentication (`\x18Bitcoin Signed Message:\n`)
//! - Persistent `0o600` pairing store (`ssp_vault.json`) with support for legacy Hash Vault records.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fluxd_consensus::params::Network;
use fluxd_primitives::transaction::Transaction;
use secp256k1::SecretKey;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const DEFAULT_SSP_RELAY_URL: &str = "https://relay.sspwallet.io";
pub const SSP_VAULT_FILE_NAME: &str = "ssp_vault.json";
const SSP_VAULT_SEAL_AAD: &[u8] = b"fluxd-ssp-vault-v1";

/// Process-wide serialization lock for `ssp_vault.json` read-modify-write operations.
pub fn ssp_vault_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn stage_encrypt_ssp_vault_unlocked(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
    rotated_hd_seed: Option<(Option<&str>, &[u8; 32], &str)>,
) -> Result<Option<crate::wallet::StagedPrivateFile>, String> {
    let Some(mut state) = SspVaultState::load(data_dir)? else {
        return Ok(None);
    };
    if let Some((old_fp, new_ssp_seed, new_fp)) = rotated_hd_seed {
        if !state.has_any_pairing_data() && state.hd_fingerprint_hex.as_deref() == old_fp {
            let relay_url = state.relay_url.clone();
            let mut rotated = SspVaultState::from_seed(new_ssp_seed, Some(&relay_url))?;
            rotated.hd_fingerprint_hex = Some(new_fp.to_string());
            state = rotated;
        }
    }
    state.seal_secrets_with_key(network, key)?;
    let json = serde_json::to_string_pretty(&state)
        .map_err(|e| format!("failed to serialize ssp vault: {e}"))?;
    let path = SspVaultState::path_for(data_dir);
    let staged = crate::wallet::StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

pub fn stage_reencrypt_ssp_vault_unlocked(
    data_dir: &Path,
    network: Network,
    old_key: &[u8; 32],
    new_key: &[u8; 32],
    require_sealed: bool,
) -> Result<Option<crate::wallet::StagedPrivateFile>, String> {
    let Some(mut state) = SspVaultState::load(data_dir)? else {
        return Ok(None);
    };
    if require_sealed && (state.has_unsealed_secrets() || state.integrity_mac_hex.is_none()) {
        return Err(
            "ssp_vault.json is unsealed or missing integrity MAC while wallet sidecars are sealed; refusing to re-encrypt possible downgrade"
                .to_string(),
        );
    }
    state.unseal_secrets_with_key(network, old_key)?;
    state.seal_secrets_with_key(network, new_key)?;
    let json = serde_json::to_string_pretty(&state)
        .map_err(|e| format!("failed to serialize ssp vault: {e}"))?;
    let path = SspVaultState::path_for(data_dir);
    let staged = crate::wallet::StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

pub fn verify_sealed_ssp_vault_with_key(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
) -> Result<(), String> {
    let Some(state) = SspVaultState::load(data_dir)? else {
        return Ok(());
    };
    if state.has_unsealed_secrets() {
        return Err(
            "ssp_vault.json contains unsealed plaintext secrets while wallet sidecars are sealed; possible downgrade or tampering"
                .to_string(),
        );
    }
    let payload = state.canonical_mac_payload()?;
    let expected = crate::wallet::Wallet::compute_sidecar_mac_with_key(
        network,
        key,
        SSP_VAULT_MAC_DOMAIN,
        &payload,
    );
    state.verify_integrity_mac_bytes(expected, true)
}

pub fn has_populated_state(data_dir: &Path) -> bool {
    let path = SspVaultState::path_for(data_dir);
    if !path.exists() {
        return false;
    }
    match SspVaultState::load(data_dir) {
        Ok(Some(state)) => state.has_any_pairing_data(),
        Ok(None) => false,
        Err(_) => true,
    }
}

/// If `ssp_vault.json` exists on disk with no received pairing keys or legacy Hash Vault data,
/// realigns its seed to the wallet's restored HD seed (preserving `relay_url`). Funded/paired
/// SSP states are never overwritten.
pub fn reset_empty_ssp_vault_for_hd_restore(
    data_dir: &Path,
    wallet: &crate::wallet::Wallet,
) -> Result<(), String> {
    let Some(mut existing) = SspVaultState::load(data_dir)? else {
        return Ok(());
    };
    if existing.has_any_pairing_data() {
        return Ok(());
    }
    if wallet.is_encrypted() {
        existing.unseal_with_wallet(wallet)?;
    }
    let Some(hd_seed) = wallet.derive_hd_ssp_seed().map_err(|e| e.to_string())? else {
        return Ok(());
    };
    let mut fresh = SspVaultState::from_seed(hd_seed.as_ref(), Some(&existing.relay_url))?;
    fresh.hd_fingerprint_hex = wallet.hd_fingerprint_hex();
    fresh.save_with_wallet(data_dir, wallet)
}

pub use fluxd_primitives::hash::{hex_decode, hex_encode};
pub use fluxd_vaults::ssp::*;

// ---------------------------------------------------------------------------
// Persistent SSP + Hash Vault State (`<data_dir>/ssp_vault.json`, 0o600)
// ---------------------------------------------------------------------------

#[derive(Clone, Serialize, Deserialize)]
pub struct PqVaultRecord {
    pub kind: String, // "pq_1of1" or "pq_2of2_multisig"
    pub address: String,
    pub redeem_script_hex: String,
    pub commits_hex: Vec<String>,
    pub pubkeys_hex: Vec<String>,
    pub preimages_hex: Vec<String>,
    pub created_at: u64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub spent_txid: Option<String>,
    /// Broadcast spend txid awaiting on-chain confirmation before marking spent/archived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_spend_txid: Option<String>,
    /// Deterministic HMAC-SHA256 derivation index from `master_seed_hex` (`None` = legacy random vault).
    #[serde(default)]
    pub derivation_index: Option<u32>,
}

impl std::fmt::Debug for PqVaultRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqVaultRecord")
            .field("kind", &self.kind)
            .field("address", &self.address)
            .field("commits_count", &self.commits_hex.len())
            .field("pubkeys_count", &self.pubkeys_hex.len())
            .field("preimages_hex", &"<redacted>")
            .field("created_at", &self.created_at)
            .field("archived", &self.archived)
            .field("spent_txid", &self.spent_txid)
            .field("pending_spend_txid", &self.pending_spend_txid)
            .field("derivation_index", &self.derivation_index)
            .finish()
    }
}

/// Canonical MAC projection for `PqVaultRecord` excluding mutable spend bookkeeping fields
/// (`archived`, `spent_txid`, `pending_spend_txid`) that may be updated while the wallet is
/// locked (H2), while authenticating every cryptographic key, script, commitment, and secret.
#[derive(Serialize)]
pub(crate) struct PqVaultMacView<'a> {
    pub kind: &'a str,
    pub address: &'a str,
    pub redeem_script_hex: &'a str,
    pub commits_hex: &'a [String],
    pub pubkeys_hex: &'a [String],
    pub preimages_hex: &'a [String],
    pub created_at: u64,
    pub derivation_index: Option<u32>,
}

impl PqVaultRecord {
    pub(crate) fn mac_view(&self) -> PqVaultMacView<'_> {
        PqVaultMacView {
            kind: &self.kind,
            address: &self.address,
            redeem_script_hex: &self.redeem_script_hex,
            commits_hex: &self.commits_hex,
            pubkeys_hex: &self.pubkeys_hex,
            preimages_hex: &self.preimages_hex,
            created_at: self.created_at,
            derivation_index: self.derivation_index,
        }
    }
}

impl Drop for PqVaultRecord {
    fn drop(&mut self) {
        for pre in &mut self.preimages_hex {
            pre.zeroize();
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SspPendingTxProposal {
    /// Expected spent outpoints `(display_txid_hex, vout)` in exact input order.
    pub inputs: Vec<(String, u32)>,
    /// Expected outputs `(value_zat, script_pubkey_hex)` in exact output order.
    pub outputs: Vec<(i64, String)>,
    pub version: i32,
    pub f_overwintered: bool,
    pub version_group_id: u32,
    pub lock_time: u32,
    pub expiry_height: u32,
    pub created_at: u64,
}

impl SspPendingTxProposal {
    pub fn from_transaction(tx: &Transaction, created_at: u64) -> Self {
        let inputs = tx
            .vin
            .iter()
            .map(|vin| {
                (
                    crate::stats::hash256_to_hex(&vin.prevout.hash),
                    vin.prevout.index,
                )
            })
            .collect();
        let outputs = tx
            .vout
            .iter()
            .map(|vout| (vout.value, hex_encode(&vout.script_pubkey)))
            .collect();
        Self {
            inputs,
            outputs,
            version: tx.version,
            f_overwintered: tx.f_overwintered,
            version_group_id: tx.version_group_id,
            lock_time: tx.lock_time,
            expiry_height: tx.expiry_height,
            created_at,
        }
    }

    /// Verifies that a relay-returned signed raw transaction matches the exact locally built
    /// inputs, outputs, and header parameters of this pending proposal before broadcast.
    pub fn verify_signed_raw_tx(&self, raw_tx: &[u8]) -> Result<Transaction, String> {
        let tx = Transaction::consensus_decode(raw_tx)
            .map_err(|err| format!("relay returned invalid signed transaction bytes: {err:?}"))?;
        if tx.version != self.version
            || tx.f_overwintered != self.f_overwintered
            || tx.version_group_id != self.version_group_id
            || tx.lock_time != self.lock_time
            || tx.expiry_height != self.expiry_height
        {
            return Err(
                "relay signed transaction header fields do not match pending local proposal"
                    .to_string(),
            );
        }
        if tx.value_balance != 0
            || !tx.shielded_spends.is_empty()
            || !tx.shielded_outputs.is_empty()
            || !tx.join_splits.is_empty()
            || tx.fluxnode.is_some()
        {
            return Err(
                "relay signed transaction contains unexpected shielded or fluxnode fields"
                    .to_string(),
            );
        }
        if tx.vin.len() != self.inputs.len() {
            return Err(format!(
                "relay signed transaction input count ({}) does not match pending local proposal ({})",
                tx.vin.len(),
                self.inputs.len()
            ));
        }
        for (idx, (vin, (exp_txid, exp_vout))) in tx.vin.iter().zip(self.inputs.iter()).enumerate()
        {
            let got_txid = crate::stats::hash256_to_hex(&vin.prevout.hash);
            if !got_txid.eq_ignore_ascii_case(exp_txid) || vin.prevout.index != *exp_vout {
                return Err(format!(
                    "relay signed transaction input #{idx} ({got_txid}:{}) does not match pending local proposal ({exp_txid}:{exp_vout})",
                    vin.prevout.index
                ));
            }
        }
        if tx.vout.len() != self.outputs.len() {
            return Err(format!(
                "relay signed transaction output count ({}) does not match pending local proposal ({})",
                tx.vout.len(),
                self.outputs.len()
            ));
        }
        for (idx, (vout, (exp_value, exp_spk))) in
            tx.vout.iter().zip(self.outputs.iter()).enumerate()
        {
            let got_spk = hex_encode(&vout.script_pubkey);
            if vout.value != *exp_value || !got_spk.eq_ignore_ascii_case(exp_spk) {
                return Err(format!(
                    "relay signed transaction output #{idx} does not match pending local proposal (value or destination script mismatch)"
                ));
            }
        }
        Ok(tx)
    }
}

const SSP_VAULT_MAC_DOMAIN: &[u8] = b"fluxd-ssp-vault-mac-v1";

#[derive(Clone, Serialize, Deserialize)]
pub struct SspVaultState {
    /// Hex-encoded 32-byte domain-separated sub-seed (or legacy 64-byte seed) for BIP 48 SSP derivation.
    pub master_seed_hex: String,
    /// Active HD wallet 4-byte master fingerprint hex when this SSP state was derived from the
    /// wallet's unified BIP-39 HD seed (`None` for independent/legacy SSP seeds) (H4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hd_fingerprint_hex: Option<String>,
    /// Relay URL (defaults to `https://relay.sspwallet.io`, or custom/self-hosted relay).
    pub relay_url: String,
    /// Wallet's BTC BIP 48 identity xpub (`m/48'/0'/0'/2'`).
    pub wallet_btc_xpub: String,
    /// Wallet's Flux BIP 48 P2SH xpub (`m/48'/19167'/0'/0'`).
    pub wallet_flux_xpub: String,
    /// Wallet's single-sig BTC P2PKH identity address (`m/48'/0'/0'/2'/10/0`).
    pub wallet_identity: String,
    /// Paired SSP Key mobile BTC identity xpub (set once phone scans QR).
    pub key_btc_xpub: Option<String>,
    /// Paired SSP Key mobile Flux xpub (set once phone syncs Flux chain).
    pub key_flux_xpub: Option<String>,
    /// Combined 2-of-2 P2WSH `wkIdentity` (`bc1q...`) used for relay actions.
    pub wk_identity: Option<String>,
    /// 71-byte `wkIdentity` witness script hex (for RA-4 relay auth headers).
    pub wk_witness_script_hex: Option<String>,
    /// Whether the operator has verified `wk_identity` out-of-band against their SSP Key phone
    /// (true for manual xpub pairing or explicitly confirmed relay TOFU pairing; false until
    /// confirmed after initial relay TOFU pairing).
    #[serde(default)]
    pub wk_identity_confirmed: bool,
    /// Whether the operator has verified the derived Flux 2-of-2 address #0 out-of-band against
    /// SSP Key (true for manual xpub pairing or explicitly confirmed relay Pass-2 pairing; false
    /// until confirmed after Pass-2 relay Flux sync).
    #[serde(default)]
    pub flux_address_confirmed: bool,
    /// Locally constructed pending SSP transaction proposal awaiting relay cosign approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_tx_proposal: Option<SspPendingTxProposal>,
    /// Next Flux receive address index (`m/48'/19167'/0'/0'/0/{idx}`).
    pub next_receive_index: u32,
    /// Next Flux change address index (`m/48'/19167'/0'/0'/1/{idx}`).
    pub next_change_index: u32,
    /// Legacy migration field (PQ vaults now live in dedicated `pq_vault.json`).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub next_pq_single_index: u32,
    /// Legacy migration field (PQ vaults now live in dedicated `pq_vault.json`).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub next_pq_multisig_index: u32,
    /// Legacy migration field (PQ vaults are auto-migrated into `pq_vault.json`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pq_vaults: Vec<PqVaultRecord>,
    /// DEK-derived HMAC-SHA256 tag authenticating the sealed SSP pairing state and TOFU flags
    /// against tampering or plaintext downgrade attacks (M1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_mac_hex: Option<String>,
}

impl std::fmt::Debug for SspVaultState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SspVaultState")
            .field("master_seed_hex", &"<redacted>")
            .field("hd_fingerprint_hex", &self.hd_fingerprint_hex)
            .field("relay_url", &self.relay_url)
            .field("wallet_identity", &self.wallet_identity)
            .field("wk_identity", &self.wk_identity)
            .field("wk_identity_confirmed", &self.wk_identity_confirmed)
            .field("flux_address_confirmed", &self.flux_address_confirmed)
            .field("has_pending_proposal", &self.pending_tx_proposal.is_some())
            .field("next_receive_index", &self.next_receive_index)
            .field("next_change_index", &self.next_change_index)
            .field("pq_vaults_count", &self.pq_vaults.len())
            .field("has_integrity_mac", &self.integrity_mac_hex.is_some())
            .finish()
    }
}

impl Drop for SspVaultState {
    fn drop(&mut self) {
        self.master_seed_hex.zeroize();
        for vault in &mut self.pq_vaults {
            for pre in &mut vault.preimages_hex {
                pre.zeroize();
            }
        }
    }
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

impl SspVaultState {
    pub fn generate_new(relay_url: Option<&str>) -> Result<Self, String> {
        for _ in 0..32 {
            let seed = crate::crypto_rng::random_array::<32>()?;
            if let Ok(state) = Self::from_seed(seed.as_ref(), relay_url) {
                return Ok(state);
            }
        }
        Err("failed to generate valid BIP32 master seed from OS CSPRNG".to_string())
    }

    pub fn from_seed(seed: &[u8], relay_url: Option<&str>) -> Result<Self, String> {
        let master = ExtendedPrivKey::from_seed(seed)?;
        let btc_acct = master.derive_path("m/48'/0'/0'/2'")?;
        let flux_acct = master.derive_path("m/48'/19167'/0'/0'")?;
        let btc_xpub = btc_acct.to_xpub()?;
        let flux_xpub = flux_acct.to_xpub()?;
        let id_pk = btc_xpub.derive_child(10)?.derive_child(0)?.pubkey;
        let wallet_identity = btc_p2pkh_address(&id_pk);

        Ok(Self {
            master_seed_hex: hex_encode(seed),
            hd_fingerprint_hex: None,
            relay_url: relay_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_SSP_RELAY_URL)
                .trim_end_matches('/')
                .to_string(),
            wallet_btc_xpub: btc_xpub.to_base58(),
            wallet_flux_xpub: flux_xpub.to_base58(),
            wallet_identity,
            key_btc_xpub: None,
            key_flux_xpub: None,
            wk_identity: None,
            wk_witness_script_hex: None,
            wk_identity_confirmed: false,
            flux_address_confirmed: false,
            pending_tx_proposal: None,
            next_receive_index: 1,
            next_change_index: 0,
            next_pq_single_index: 0,
            next_pq_multisig_index: 0,
            pq_vaults: Vec::new(),
            integrity_mac_hex: None,
        })
    }

    fn canonical_mac_payload(&self) -> Result<Vec<u8>, String> {
        #[derive(Serialize)]
        struct MacView<'a> {
            master_seed_hex: &'a str,
            hd_fingerprint_hex: &'a Option<String>,
            relay_url: &'a str,
            wallet_btc_xpub: &'a str,
            wallet_flux_xpub: &'a str,
            wallet_identity: &'a str,
            key_btc_xpub: &'a Option<String>,
            key_flux_xpub: &'a Option<String>,
            wk_identity: &'a Option<String>,
            wk_witness_script_hex: &'a Option<String>,
            wk_identity_confirmed: bool,
            flux_address_confirmed: bool,
            pending_tx_proposal: &'a Option<SspPendingTxProposal>,
            next_receive_index: u32,
            next_change_index: u32,
            pq_vaults: Vec<PqVaultMacView<'a>>,
        }
        serde_json::to_vec(&MacView {
            master_seed_hex: &self.master_seed_hex,
            hd_fingerprint_hex: &self.hd_fingerprint_hex,
            relay_url: &self.relay_url,
            wallet_btc_xpub: &self.wallet_btc_xpub,
            wallet_flux_xpub: &self.wallet_flux_xpub,
            wallet_identity: &self.wallet_identity,
            key_btc_xpub: &self.key_btc_xpub,
            key_flux_xpub: &self.key_flux_xpub,
            wk_identity: &self.wk_identity,
            wk_witness_script_hex: &self.wk_witness_script_hex,
            wk_identity_confirmed: self.wk_identity_confirmed,
            flux_address_confirmed: self.flux_address_confirmed,
            pending_tx_proposal: &self.pending_tx_proposal,
            next_receive_index: self.next_receive_index,
            next_change_index: self.next_change_index,
            pq_vaults: self.pq_vaults.iter().map(PqVaultRecord::mac_view).collect(),
        })
        .map_err(|e| format!("failed to serialize ssp vault MAC payload: {e}"))
    }

    fn verify_integrity_mac_bytes(
        &self,
        expected_mac: [u8; 32],
        require_mac: bool,
    ) -> Result<(), String> {
        let Some(mac_hex) = self.integrity_mac_hex.as_deref() else {
            if require_mac {
                return Err(
                    "ssp_vault.json is missing its integrity MAC while wallet is sealed; possible tampering or downgrade"
                        .to_string(),
                );
            }
            return Ok(());
        };
        let raw = hex_decode(mac_hex)
            .map_err(|_| "ssp_vault.json has malformed integrity_mac_hex".to_string())?;
        let actual: [u8; 32] = raw
            .try_into()
            .map_err(|_| "ssp_vault.json integrity_mac_hex has invalid length".to_string())?;
        if !crate::hd_wallet::ct_eq_32(&actual, &expected_mac) {
            return Err(
                "ssp_vault.json failed integrity MAC verification; possible tampering or corruption"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn master_seed_bytes(&self) -> Result<Vec<u8>, String> {
        let raw = hex_decode(&self.master_seed_hex)?;
        if raw.len() < 16 {
            return Err("master_seed_hex is too short".to_string());
        }
        Ok(raw)
    }

    pub fn path_for(data_dir: &Path) -> PathBuf {
        data_dir.join(SSP_VAULT_FILE_NAME)
    }

    pub fn load(data_dir: &Path) -> Result<Option<Self>, String> {
        Self::load_from_path(&Self::path_for(data_dir))
    }

    pub fn load_from_path(path: &Path) -> Result<Option<Self>, String> {
        #[derive(Deserialize)]
        struct ConfirmationFlags {
            #[serde(default)]
            wk_identity_confirmed: Option<bool>,
            #[serde(default)]
            flux_address_confirmed: Option<bool>,
        }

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
        let flags: ConfirmationFlags =
            serde_json::from_str(&raw).map_err(|e| format!("invalid {}: {e}", path.display()))?;
        let mut state: Self =
            serde_json::from_str(&raw).map_err(|e| format!("invalid {}: {e}", path.display()))?;
        // Preserve already-completed Flux pairings saved prior to explicit TOFU confirmation.
        if flags.wk_identity_confirmed.is_none() && state.key_flux_xpub.is_some() {
            state.wk_identity_confirmed = true;
        }
        if flags.flux_address_confirmed.is_none() && state.key_flux_xpub.is_some() {
            state.flux_address_confirmed = true;
        }
        Ok(Some(state))
    }

    pub fn is_sealed(&self) -> bool {
        self.master_seed_hex.starts_with("enc:v1:")
            || self
                .pq_vaults
                .iter()
                .any(|v| v.preimages_hex.iter().any(|p| p.starts_with("enc:v1:")))
    }

    pub fn has_unsealed_secrets(&self) -> bool {
        !self.master_seed_hex.starts_with("enc:v1:")
            || self
                .pq_vaults
                .iter()
                .any(|v| v.preimages_hex.iter().any(|p| !p.starts_with("enc:v1:")))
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
                SSP_VAULT_SEAL_AAD,
                self.master_seed_hex.as_bytes(),
            )
            .map_err(|e| e.to_string())?;
            self.master_seed_hex.zeroize();
            self.master_seed_hex = ct;
        }
        for vault in &mut self.pq_vaults {
            for pre in &mut vault.preimages_hex {
                if !pre.starts_with("enc:v1:") {
                    let ct = crate::wallet::Wallet::seal_secret_with_key(
                        network,
                        key,
                        SSP_VAULT_SEAL_AAD,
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
            SSP_VAULT_MAC_DOMAIN,
            &payload,
        );
        self.integrity_mac_hex = Some(hex_encode(&mac));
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
                SSP_VAULT_MAC_DOMAIN,
                &payload,
            );
            self.verify_integrity_mac_bytes(expected, false)?;
        }
        if self.master_seed_hex.starts_with("enc:v1:") {
            let pt = crate::wallet::Wallet::unseal_secret_with_key(
                network,
                key,
                SSP_VAULT_SEAL_AAD,
                &self.master_seed_hex,
            )
            .map_err(|e| e.to_string())?;
            self.master_seed_hex = String::from_utf8(pt).map_err(|err| {
                err.into_bytes().zeroize();
                "invalid utf8 in sealed ssp seed".to_string()
            })?;
        }
        for vault in &mut self.pq_vaults {
            for pre in &mut vault.preimages_hex {
                if pre.starts_with("enc:v1:") {
                    let pt = crate::wallet::Wallet::unseal_secret_with_key(
                        network,
                        key,
                        SSP_VAULT_SEAL_AAD,
                        pre,
                    )
                    .map_err(|e| e.to_string())?;
                    *pre = String::from_utf8(pt).map_err(|err| {
                        err.into_bytes().zeroize();
                        "invalid utf8 in sealed ssp pq preimage".to_string()
                    })?;
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn unseal_with_wallet(&mut self, wallet: &crate::wallet::Wallet) -> Result<(), String> {
        if wallet.is_encrypted() {
            if wallet.sidecars_sealed() && self.has_unsealed_secrets() {
                return Err(
                    "ssp_vault.json contains unsealed plaintext secrets while wallet is sealed; possible downgrade or tampering"
                        .to_string(),
                );
            }
            if self.integrity_mac_hex.is_some() || wallet.sidecars_sealed() {
                let payload = self.canonical_mac_payload()?;
                let expected = wallet
                    .compute_sidecar_mac(SSP_VAULT_MAC_DOMAIN, &payload)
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
                .unseal_external_secret(SSP_VAULT_SEAL_AAD, &self.master_seed_hex)
                .map_err(|e| e.to_string())?;
            self.master_seed_hex = String::from_utf8(pt).map_err(|err| {
                err.into_bytes().zeroize();
                "invalid utf8 in sealed ssp seed".to_string()
            })?;
        }
        for vault in &mut self.pq_vaults {
            for pre in &mut vault.preimages_hex {
                if pre.starts_with("enc:v1:") {
                    let pt = wallet
                        .unseal_external_secret(SSP_VAULT_SEAL_AAD, pre)
                        .map_err(|e| e.to_string())?;
                    *pre = String::from_utf8(pt).map_err(|err| {
                        err.into_bytes().zeroize();
                        "invalid utf8 in sealed ssp pq preimage".to_string()
                    })?;
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn load_unsealed_with_wallet(
        data_dir: &Path,
        wallet: &crate::wallet::Wallet,
    ) -> Result<Option<Self>, String> {
        let Some(mut state) = Self::load(data_dir)? else {
            return Ok(None);
        };
        if state.is_sealed() || wallet.is_encrypted() {
            state.unseal_with_wallet(wallet)?;
        }
        Ok(Some(state))
    }

    pub fn load_or_create_with_wallet(
        data_dir: &Path,
        relay_url: Option<&str>,
        wallet: &crate::wallet::Wallet,
    ) -> Result<Self, String> {
        if let Some(existing) = Self::load_unsealed_with_wallet(data_dir, wallet)? {
            return Ok(existing);
        }
        if wallet.is_encrypted() {
            wallet.require_unlocked_ref().map_err(|e| e.to_string())?;
        }
        let fresh =
            if let Some(hd_ssp_seed) = wallet.derive_hd_ssp_seed().map_err(|e| e.to_string())? {
                let mut state = Self::from_seed(hd_ssp_seed.as_ref(), relay_url)?;
                state.hd_fingerprint_hex = wallet.hd_fingerprint_hex();
                state
            } else {
                Self::generate_new(relay_url)?
            };
        fresh.save_with_wallet(data_dir, wallet)?;
        Ok(fresh)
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
        if !sealed.master_seed_hex.starts_with("enc:v1:") {
            if let Some(ct) = wallet
                .seal_external_secret(SSP_VAULT_SEAL_AAD, sealed.master_seed_hex.as_bytes())
                .map_err(|e| e.to_string())?
            {
                sealed.master_seed_hex.zeroize();
                sealed.master_seed_hex = ct;
            }
        }
        for vault in &mut sealed.pq_vaults {
            for pre in &mut vault.preimages_hex {
                if !pre.starts_with("enc:v1:") {
                    if let Some(ct) = wallet
                        .seal_external_secret(SSP_VAULT_SEAL_AAD, pre.as_bytes())
                        .map_err(|e| e.to_string())?
                    {
                        pre.zeroize();
                        *pre = ct;
                    }
                }
            }
        }
        let payload = sealed.canonical_mac_payload()?;
        if let Some(mac) = wallet
            .compute_sidecar_mac(SSP_VAULT_MAC_DOMAIN, &payload)
            .map_err(|e| e.to_string())?
        {
            sealed.integrity_mac_hex = Some(hex_encode(&mac));
        }
        sealed.save(data_dir)
    }

    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        fs::create_dir_all(data_dir)
            .map_err(|e| format!("failed to create {}: {e}", data_dir.display()))?;
        let path = Self::path_for(data_dir);
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize ssp vault: {e}"))?;
        crate::wallet::write_private_file_atomic(&path, json.as_bytes())
            .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
        Ok(())
    }

    /// Writes an owner-only timestamped backup (`ssp_vault.json.bak.<ts>`), preserving the
    /// sealed on-disk bytes when present or sealing with the wallet key when encrypted.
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
            fs::read(&live_path)
                .map_err(|e| format!("failed to read {} for backup: {e}", live_path.display()))?
        } else if wallet.is_encrypted() {
            let mut sealed = self.clone();
            if !sealed.master_seed_hex.starts_with("enc:v1:") {
                if let Some(ct) = wallet
                    .seal_external_secret(SSP_VAULT_SEAL_AAD, sealed.master_seed_hex.as_bytes())
                    .map_err(|e| e.to_string())?
                {
                    sealed.master_seed_hex.zeroize();
                    sealed.master_seed_hex = ct;
                }
            }
            for vault in &mut sealed.pq_vaults {
                for pre in &mut vault.preimages_hex {
                    if !pre.starts_with("enc:v1:") {
                        if let Some(ct) = wallet
                            .seal_external_secret(SSP_VAULT_SEAL_AAD, pre.as_bytes())
                            .map_err(|e| e.to_string())?
                        {
                            pre.zeroize();
                            *pre = ct;
                        }
                    }
                }
            }
            let payload = sealed.canonical_mac_payload()?;
            if let Some(mac) = wallet
                .compute_sidecar_mac(SSP_VAULT_MAC_DOMAIN, &payload)
                .map_err(|e| e.to_string())?
            {
                sealed.integrity_mac_hex = Some(hex_encode(&mac));
            }
            serde_json::to_vec_pretty(&sealed)
                .map_err(|e| format!("failed to serialize sealed ssp vault backup: {e}"))?
        } else {
            serde_json::to_vec_pretty(self)
                .map_err(|e| format!("failed to serialize ssp vault backup: {e}"))?
        };
        for suffix in 0u32..1000 {
            let name = if suffix == 0 {
                format!("{SSP_VAULT_FILE_NAME}.bak.{ts}")
            } else {
                format!("{SSP_VAULT_FILE_NAME}.bak.{ts}.{suffix}")
            };
            let path = data_dir.join(name);
            match crate::wallet::write_private_file_new(&path, &bytes) {
                Ok(()) => return Ok(path),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!(
                        "failed to write SSP vault backup {}: {err}",
                        path.display()
                    ));
                }
            }
        }
        Err("failed to allocate unique timestamped SSP vault backup filename".to_string())
    }

    /// Protect paired keys and legacy Hash Vault data from automatic seed replacement.
    /// A derivation index can be the only remaining sign that this seed was used.
    pub fn has_any_pairing_data(&self) -> bool {
        self.key_btc_xpub.is_some()
            || self.key_flux_xpub.is_some()
            || self.wk_identity.is_some()
            || self.wk_witness_script_hex.is_some()
            || !self.pq_vaults.is_empty()
            || self.next_pq_single_index != 0
            || self.next_pq_multisig_index != 0
    }

    pub fn is_paired_identity(&self) -> bool {
        self.key_btc_xpub.is_some() && self.wk_identity.is_some()
    }

    pub fn is_wk_identity_confirmed(&self) -> bool {
        self.is_paired_identity() && self.wk_identity_confirmed
    }

    pub fn is_flux_address_confirmed(&self) -> bool {
        self.key_flux_xpub.is_some() && self.flux_address_confirmed
    }

    pub fn is_awaiting_flux_confirmation(&self) -> bool {
        self.key_flux_xpub.is_some()
            && !self.flux_address_confirmed
            && (!self.is_paired_identity() || self.wk_identity_confirmed)
    }

    pub fn is_paired_flux(&self) -> bool {
        self.key_flux_xpub.is_some()
            && self.flux_address_confirmed
            && (!self.is_paired_identity() || self.wk_identity_confirmed)
    }

    /// QR payload for SSP Key mobile app initial identity pairing (`btc:<wallet_btc_xpub>`).
    pub fn identity_pairing_qr(&self) -> String {
        format!("btc:{}", self.wallet_btc_xpub)
    }

    /// QR payload for SSP Key mobile app Flux chain pairing (`flux:<wallet_flux_xpub>`).
    pub fn flux_pairing_qr(&self, network: Network) -> String {
        format!("{}:{}", ssp_flux_chain_id(network), self.wallet_flux_xpub)
    }

    /// Records a directly provided/verified mobile SSP Key BTC identity `xpub` and marks
    /// `wk_identity_confirmed = true`.
    pub fn pair_btc_key_xpub(&mut self, key_btc_xpub_str: &str) -> Result<String, String> {
        let wk_id = self.pair_btc_key_xpub_tofu(key_btc_xpub_str)?;
        self.wk_identity_confirmed = true;
        Ok(wk_id)
    }

    /// Records a relay-learned mobile SSP Key BTC identity `xpub` (TOFU) without marking it
    /// confirmed; the operator must verify `wkIdentity` out-of-band before Flux cosigner pairing
    /// or receive-address derivation proceeds.
    pub fn pair_btc_key_xpub_tofu(&mut self, key_btc_xpub_str: &str) -> Result<String, String> {
        let w_xpub = ExtendedPubKey::from_base58(&self.wallet_btc_xpub)?;
        let k_xpub = ExtendedPubKey::from_base58(key_btc_xpub_str)?;
        let (wk_id, witness_script) = derive_ssp_wk_identity(&w_xpub, &k_xpub)?;
        self.key_btc_xpub = Some(k_xpub.to_base58());
        self.wk_identity = Some(wk_id.clone());
        self.wk_witness_script_hex = Some(hex_encode(&witness_script));
        self.wk_identity_confirmed = false;
        Ok(wk_id)
    }

    /// Marks the currently paired `wkIdentity` fingerprint as verified by the operator.
    /// If `expected_wk` is provided, requires exact match before confirming.
    pub fn confirm_wk_identity(&mut self, expected_wk: Option<&str>) -> Result<String, String> {
        let Some(actual) = self.wk_identity.clone() else {
            return Err("SSP identity is not paired yet".to_string());
        };
        if let Some(expected) = expected_wk.map(str::trim).filter(|s| !s.is_empty()) {
            if expected != actual {
                return Err(format!(
                    "wkIdentity fingerprint mismatch (expected {actual}, got {expected})"
                ));
            }
        }
        self.wk_identity_confirmed = true;
        Ok(actual)
    }

    /// Rejects and clears an unconfirmed relay TOFU pairing so the operator can cleanly restart
    /// pairing without deleting their vault or using raw RPC. Refuses to wipe an already-confirmed
    /// pairing.
    pub fn reject_unconfirmed_tofu_pairing(&mut self) -> Result<(), String> {
        if !self.is_paired_identity() {
            return Err("no pending SSP identity pairing to reject".to_string());
        }
        if self.wk_identity_confirmed {
            return Err(
                "SSP identity is already confirmed; refusing to clear confirmed pairing"
                    .to_string(),
            );
        }
        self.key_btc_xpub = None;
        self.key_flux_xpub = None;
        self.wk_identity = None;
        self.wk_witness_script_hex = None;
        self.wk_identity_confirmed = false;
        self.flux_address_confirmed = false;
        Ok(())
    }

    /// Records a directly provided/verified mobile SSP Key Flux `xpub`, marks it confirmed, and
    /// returns address #0 (`t3...`).
    pub fn pair_flux_key_xpub(
        &mut self,
        key_flux_xpub_str: &str,
        network: Network,
    ) -> Result<SspFluxAddress, String> {
        let addr0 = self.pair_flux_key_xpub_tofu(key_flux_xpub_str, network)?;
        self.flux_address_confirmed = true;
        Ok(addr0)
    }

    /// Records a relay-learned mobile SSP Key Flux `xpub` (TOFU) without marking it confirmed;
    /// the operator must verify Flux 2-of-2 address #0 against SSP Key before receiving or
    /// spending funds.
    pub fn pair_flux_key_xpub_tofu(
        &mut self,
        key_flux_xpub_str: &str,
        network: Network,
    ) -> Result<SspFluxAddress, String> {
        let w_xpub = ExtendedPubKey::from_base58(&self.wallet_flux_xpub)?;
        let k_xpub = ExtendedPubKey::from_base58(key_flux_xpub_str)?;
        let addr0 = derive_ssp_flux_address(&w_xpub, &k_xpub, 0, 0, network)?;
        self.key_flux_xpub = Some(k_xpub.to_base58());
        self.flux_address_confirmed = false;
        if self.next_receive_index == 0 {
            self.next_receive_index = 1;
        }
        Ok(addr0)
    }

    /// Derives Flux 2-of-2 address #0 whenever `key_flux_xpub` is present (including while
    /// awaiting operator confirmation after Pass-2 relay sync).
    pub fn pending_flux_address_0(
        &self,
        network: Network,
    ) -> Result<Option<SspFluxAddress>, String> {
        let Some(k_str) = self.key_flux_xpub.as_deref() else {
            return Ok(None);
        };
        let w_xpub = ExtendedPubKey::from_base58(&self.wallet_flux_xpub)?;
        let k_xpub = ExtendedPubKey::from_base58(k_str)?;
        derive_ssp_flux_address(&w_xpub, &k_xpub, 0, 0, network).map(Some)
    }

    /// Marks the currently paired Flux 2-of-2 address #0 as verified by the operator.
    /// If `expected_address` is supplied, requires exact match before confirming.
    pub fn confirm_flux_address(
        &mut self,
        expected_address: Option<&str>,
        network: Network,
    ) -> Result<SspFluxAddress, String> {
        let Some(addr0) = self.pending_flux_address_0(network)? else {
            return Err("SSP Flux cosigner is not paired yet".to_string());
        };
        if let Some(expected) = expected_address.map(str::trim).filter(|s| !s.is_empty()) {
            if expected != addr0.address {
                return Err(format!(
                    "SSP Flux address #0 mismatch (expected {}, got {expected})",
                    addr0.address
                ));
            }
        }
        self.flux_address_confirmed = true;
        Ok(addr0)
    }

    /// Rejects and clears an unconfirmed relay Flux Pass-2 pairing without clearing the already
    /// confirmed BTC identity pairing. Refuses to wipe an already-confirmed Flux pairing.
    pub fn reject_unconfirmed_flux_pairing(&mut self) -> Result<(), String> {
        if self.key_flux_xpub.is_none() {
            return Err("no pending SSP Flux pairing to reject".to_string());
        }
        if self.flux_address_confirmed {
            return Err(
                "SSP Flux address is already confirmed; refusing to clear confirmed pairing"
                    .to_string(),
            );
        }
        self.key_flux_xpub = None;
        self.flux_address_confirmed = false;
        Ok(())
    }

    /// Derives all currently allocated Flux 2-of-2 receive addresses (`0..next_receive_index`).
    /// Returns empty until both `wk_identity_confirmed` (when BTC identity is paired) and
    /// `flux_address_confirmed` are verified.
    pub fn derive_flux_receive_addresses(
        &self,
        network: Network,
    ) -> Result<Vec<SspFluxAddress>, String> {
        const MAX_SSP_DERIVE_COUNT: u32 = 256;
        if (self.is_paired_identity() && !self.wk_identity_confirmed)
            || !self.flux_address_confirmed
        {
            return Ok(Vec::new());
        }
        let Some(k_str) = self.key_flux_xpub.as_deref() else {
            return Ok(Vec::new());
        };
        let w_xpub = ExtendedPubKey::from_base58(&self.wallet_flux_xpub)?;
        let k_xpub = ExtendedPubKey::from_base58(k_str)?;
        let count = self.next_receive_index.clamp(1, MAX_SSP_DERIVE_COUNT);
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            out.push(derive_ssp_flux_address(&w_xpub, &k_xpub, 0, idx, network)?);
        }
        Ok(out)
    }

    /// Derives all allocated Flux 2-of-2 receive (`type=0`) and change (`type=1`) addresses
    /// (bounded to prevent OOM/overflow from a tampered or corrupted vault file).
    pub fn derive_flux_all_addresses(
        &self,
        network: Network,
    ) -> Result<Vec<SspFluxAddress>, String> {
        const MAX_SSP_DERIVE_COUNT: u32 = 256;
        if (self.is_paired_identity() && !self.wk_identity_confirmed)
            || !self.flux_address_confirmed
        {
            return Ok(Vec::new());
        }
        let Some(k_str) = self.key_flux_xpub.as_deref() else {
            return Ok(Vec::new());
        };
        let w_xpub = ExtendedPubKey::from_base58(&self.wallet_flux_xpub)?;
        let k_xpub = ExtendedPubKey::from_base58(k_str)?;
        let recv_count = self.next_receive_index.clamp(1, MAX_SSP_DERIVE_COUNT);
        let chg_count = self.next_change_index.min(MAX_SSP_DERIVE_COUNT);
        let total = recv_count.saturating_add(chg_count) as usize;
        let mut out = Vec::with_capacity(total);
        for idx in 0..recv_count {
            out.push(derive_ssp_flux_address(&w_xpub, &k_xpub, 0, idx, network)?);
        }
        for idx in 0..chg_count {
            out.push(derive_ssp_flux_address(&w_xpub, &k_xpub, 1, idx, network)?);
        }
        Ok(out)
    }

    /// Derives the SSP external FluxID (`m/48'/0'/0'/2'/11/0` Bitcoin P2PKH address, `1...`)
    /// directly from the public `wallet_btc_xpub` (works even while the wallet is locked).
    pub fn external_flux_id(&self) -> Result<String, String> {
        let btc_xpub = ExtendedPubKey::from_base58(&self.wallet_btc_xpub)?;
        let pk = btc_xpub.derive_child(11)?.derive_child(0)?.pubkey;
        Ok(btc_p2pkh_address(&pk))
    }

    /// Derives the SSP-compatible FluxNode identity key (`m/48'/19167'/0'/0'/12/{address_index}`),
    /// matching SSP Wallet's `generateNodeIdentityKeypair(xpriv, 12, addressIndex, 'flux')`.
    pub fn fluxnode_identity_key(
        &self,
        address_index: u32,
    ) -> Result<(SecretKey, [u8; 33]), String> {
        self.flux_signing_key(12, address_index)
    }

    /// Derives the wallet's BTC identity signing key (`m/48'/0'/0'/2'/10/0`) for relay auth.
    pub fn identity_signing_key(&self) -> Result<(SecretKey, [u8; 33]), String> {
        let mut seed = hex_decode(&self.master_seed_hex)?;
        let master = ExtendedPrivKey::from_seed(&seed)?;
        seed.zeroize();
        let node = master.derive_path("m/48'/0'/0'/2'/10/0")?;
        let sk = node.secret_key()?;
        let pk = node.public_key_bytes()?;
        Ok((sk, pk))
    }

    /// Derives the wallet's Flux signing key (`m/48'/19167'/0'/0'/{type_index}/{address_index}`).
    pub fn flux_signing_key(
        &self,
        type_index: u32,
        address_index: u32,
    ) -> Result<(SecretKey, [u8; 33]), String> {
        let mut seed = hex_decode(&self.master_seed_hex)?;
        let master = ExtendedPrivKey::from_seed(&seed)?;
        seed.zeroize();
        let path = format!("m/48'/19167'/0'/0'/{type_index}/{address_index}");
        let node = master.derive_path(&path)?;
        let sk = node.secret_key()?;
        let pk = node.public_key_bytes()?;
        Ok((sk, pk))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use base64::Engine;
    use fluxd_consensus::upgrades::{current_epoch_branch_id, UpgradeIndex};
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{TxIn, TxOut, SAPLING_VERSION_GROUP_ID};

    #[test]
    fn base58check_leading_zeros_and_errors() {
        assert_eq!(base58check_encode(&[]), "3QJmnh");
        assert!(base58check_decode("3QJmnh").unwrap().is_empty());
        assert_eq!(base58check_encode(&[0, 0, 1]), "11BwW2qR");
        assert_eq!(base58check_decode("11BwW2qR").unwrap(), [0, 0, 1]);
        for (encoded, error) in [
            ("", "base58check payload too short"),
            ("111", "base58check payload too short"),
            ("11BwW2qS", "invalid base58check checksum"),
            ("11BwW2qR ", "invalid base58 character"),
            ("0", "invalid base58 character"),
            ("é", "invalid base58 character"),
        ] {
            assert_eq!(base58check_decode(encoded).unwrap_err(), error);
        }
        for len in [77, 79] {
            let encoded = base58check_encode(&vec![0; len]);
            assert_eq!(
                ExtendedPubKey::from_base58(&encoded).unwrap_err(),
                format!("invalid xpub length {len} (expected 78)")
            );
        }
    }

    #[test]
    fn bip32_matches_official_test_vector_1() {
        // BIP 32 Test Vector 1: seed = 000102030405060708090a0b0c0d0e0f
        let seed = hex_decode("000102030405060708090a0b0c0d0e0f").unwrap();
        let master = ExtendedPrivKey::from_seed(&seed).unwrap();
        assert_eq!(
            master.to_xpub().unwrap().to_base58(),
            "xpub661MyMwAqRbcFtXgS5sYJABqqG9YLmC4Q1Rdap9gSE8NqtwybGhePY2gZ29ESFjqJoCu1Rupje8YtGqsefD265TMg7usUDFdp6W1EGMcet8"
        );

        let m_0h = master.derive_path("m/0'").unwrap();
        assert_eq!(
            m_0h.to_xpub().unwrap().to_base58(),
            "xpub68Gmy5EdvgibQVfPdqkBBCHxA5htiqg55crXYuXoQRKfDBFA1WEjWgP6LHhwBZeNK1VTsfTFUHCdrfp1bgwQ9xv5ski8PX9rL2dZXvgGDnw"
        );

        let m_0h_1 = master.derive_path("m/0'/1").unwrap();
        assert_eq!(
            m_0h_1.to_xpub().unwrap().to_base58(),
            "xpub6ASuArnXKPbfEwhqN6e3mwBcDTgzisQN1wXN9BJcM47sSikHjJf3UFHKkNAWbWMiGj7Wf5uMash7SyYq527Hqck2AxYysAA7xmALppuCkwQ"
        );

        // Public child derivation must match private child derivation!
        let pub_from_xpub = ExtendedPubKey::from_base58(&m_0h.to_xpub().unwrap().to_base58())
            .unwrap()
            .derive_child(1)
            .unwrap();
        assert_eq!(
            pub_from_xpub.to_base58(),
            m_0h_1.to_xpub().unwrap().to_base58()
        );
    }

    #[test]
    fn ssp_flux_2of2_pairing_address_signing_and_btc_message_auth_roundtrip() {
        // Simulate SSP Wallet (fluxd-rust) + SSP Key (phone) with two independent master seeds.
        let mut wallet_state = SspVaultState::from_seed(&[0x11; 32], None).unwrap();
        let phone_state = SspVaultState::from_seed(&[0x22; 32], None).unwrap();

        assert!(wallet_state.wallet_identity.starts_with('1'));
        assert!(wallet_state.identity_pairing_qr().starts_with("btc:xpub"));
        assert!(wallet_state
            .flux_pairing_qr(Network::Mainnet)
            .starts_with("flux:xpub"));

        // Pair BTC identity & Flux xpubs -> both sides MUST compute identical wkIdentity & t3 address!
        let wk_w = wallet_state
            .pair_btc_key_xpub(&phone_state.wallet_btc_xpub)
            .unwrap();
        assert!(wk_w.starts_with("bc1q"));

        let (wk_p, _) = derive_ssp_wk_identity(
            &ExtendedPubKey::from_base58(&phone_state.wallet_btc_xpub).unwrap(),
            &ExtendedPubKey::from_base58(&wallet_state.wallet_btc_xpub).unwrap(),
        )
        .unwrap();
        assert_eq!(
            wk_w, wk_p,
            "wkIdentity must be symmetric between wallet and phone"
        );

        let addr_w = wallet_state
            .pair_flux_key_xpub(&phone_state.wallet_flux_xpub, Network::Mainnet)
            .unwrap();
        assert!(addr_w.address.starts_with("t3"));
        assert_eq!(addr_w.redeem_script.len(), 71);

        let addr_p = derive_ssp_flux_address(
            &ExtendedPubKey::from_base58(&phone_state.wallet_flux_xpub).unwrap(),
            &ExtendedPubKey::from_base58(&wallet_state.wallet_flux_xpub).unwrap(),
            0,
            0,
            Network::Mainnet,
        )
        .unwrap();
        assert_eq!(addr_w.address, addr_p.address);
        assert_eq!(addr_w.redeem_script, addr_p.redeem_script);

        // Verify RA-4 Bitcoin signed-message auth roundtrip.
        let (id_sk, id_pk) = wallet_state.identity_signing_key().unwrap();
        let msg =
            r#"{"timestamp":1700000000000,"action":"read","identity":"bc1qtest","nonce":"ab"}"#;
        let sig = sign_btc_message(msg, &id_sk);
        verify_btc_message(msg, &sig, &id_pk).expect("valid RA-4 auth signature");
        assert!(verify_btc_message("tampered", &sig, &id_pk).is_err());

        // Verify full Flux Sapling v4 2-of-2 partial sign + cosign assembly passes STANDARD_SCRIPT_VERIFY_FLAGS!
        let params = fluxd_consensus::params::chain_params(Network::Mainnet);
        let h = params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height + 5;
        let branch_id = current_epoch_branch_id(h, &params.consensus.upgrades);

        let mut tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0x55; 32],
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: 0xffff_fffe,
            }],
            vout: vec![TxOut {
                value: 99_990_000,
                script_pubkey: addr_w.script_pubkey.clone(),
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

        let (sk_w, _) = wallet_state.flux_signing_key(0, 0).unwrap();
        let (sk_p, _) = phone_state.flux_signing_key(0, 0).unwrap();

        let (pk_w_out, sig_w) = sign_ssp_flux_partial_input(
            &mut tx,
            0,
            100_000_000,
            branch_id,
            &sk_w,
            &addr_w.redeem_script,
        )
        .unwrap();
        let (pk_p_out, sig_p) = sign_ssp_flux_partial_input(
            &mut tx.clone(),
            0,
            100_000_000,
            branch_id,
            &sk_p,
            &addr_w.redeem_script,
        )
        .unwrap();

        assemble_ssp_flux_2of2_input(
            &mut tx,
            0,
            100_000_000,
            branch_id,
            (&pk_w_out, &sig_w),
            (&pk_p_out, &sig_p),
            &addr_w.redeem_script,
        )
        .expect("complete SSP 2-of-2 Flux spend must pass full standard script verification");
    }

    #[test]
    fn ssp_vault_seals_and_unseals_legacy_pq_vault_preimages() {
        let mut state = SspVaultState::from_seed(&[0x5a; 32], None).unwrap();
        let orig_seed = state.master_seed_hex.clone();
        let pre1 = "11".repeat(32);
        let pre2 = "22".repeat(32);
        let pre3 = "33".repeat(32);
        state.pq_vaults.push(PqVaultRecord {
            kind: "pq_1of1".to_string(),
            address: "t3LegacySingle".to_string(),
            redeem_script_hex: "00".to_string(),
            commits_hex: vec!["aa".repeat(32)],
            pubkeys_hex: vec!["02".to_string() + &"bb".repeat(32)],
            preimages_hex: vec![pre1.clone()],
            created_at: 100,
            archived: false,
            spent_txid: None,
            pending_spend_txid: None,
            derivation_index: None,
        });
        state.pq_vaults.push(PqVaultRecord {
            kind: "pq_2of2_multisig".to_string(),
            address: "t3LegacyMulti".to_string(),
            redeem_script_hex: "00".to_string(),
            commits_hex: vec!["cc".repeat(32), "dd".repeat(32)],
            pubkeys_hex: vec![
                "02".to_string() + &"ee".repeat(32),
                "03".to_string() + &"ff".repeat(32),
            ],
            preimages_hex: vec![pre2.clone(), pre3.clone()],
            created_at: 101,
            archived: false,
            spent_txid: None,
            pending_spend_txid: None,
            derivation_index: Some(0),
        });
        assert!(!state.is_sealed());

        let key = [0x42u8; 32];
        let wrong_key = [0x99u8; 32];
        state
            .seal_secrets_with_key(Network::Mainnet, &key)
            .expect("seal ssp and legacy pq preimages");

        assert!(state.is_sealed());
        assert!(state.master_seed_hex.starts_with("enc:v1:"));
        assert_ne!(state.master_seed_hex, orig_seed);
        assert!(state.pq_vaults[0].preimages_hex[0].starts_with("enc:v1:"));
        assert_ne!(state.pq_vaults[0].preimages_hex[0], pre1);
        assert!(state.pq_vaults[1].preimages_hex[0].starts_with("enc:v1:"));
        assert_ne!(state.pq_vaults[1].preimages_hex[0], pre2);
        assert!(state.pq_vaults[1].preimages_hex[1].starts_with("enc:v1:"));
        assert_ne!(state.pq_vaults[1].preimages_hex[1], pre3);

        // Even if master_seed_hex were plaintext, any sealed pq_vault preimage marks state sealed.
        let mut partial = state.clone();
        partial.master_seed_hex = orig_seed.clone();
        assert!(partial.is_sealed());

        // Wrong key must fail to unseal.
        let mut wrong = state.clone();
        assert!(wrong
            .unseal_secrets_with_key(Network::Mainnet, &wrong_key)
            .is_err());

        // Correct key restores exact seed and every legacy PQ preimage.
        state
            .unseal_secrets_with_key(Network::Mainnet, &key)
            .expect("unseal ssp and legacy pq preimages");
        assert!(!state.is_sealed());
        assert_eq!(state.master_seed_hex, orig_seed);
        assert_eq!(state.pq_vaults[0].preimages_hex, vec![pre1]);
        assert_eq!(state.pq_vaults[1].preimages_hex, vec![pre2, pre3]);
    }

    #[test]
    fn ssp_pending_proposal_verifies_exact_tx_and_rejects_relay_substitution() {
        let mut tx = Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0x12; 32],
                    index: 1,
                },
                script_sig: Vec::new(),
                sequence: 0xffff_fffe,
            }],
            vout: vec![TxOut {
                value: 50_000_000,
                script_pubkey: vec![0x76, 0xa9, 0x14, 1, 2, 3],
            }],
            lock_time: 0,
            expiry_height: 2_050_000,
            value_balance: 0,
            shielded_spends: Vec::new(),
            shielded_outputs: Vec::new(),
            join_splits: Vec::new(),
            join_split_pub_key: [0u8; 32],
            join_split_sig: [0u8; 64],
            binding_sig: [0u8; 64],
            fluxnode: None,
        };
        let proposal = SspPendingTxProposal::from_transaction(&tx, 1_750_000_000);

        // Adding scriptSig (completing cosignature) keeps inputs & outputs identical -> passes!
        tx.vin[0].script_sig = vec![0x00, 0x01, 0xaa];
        let signed_bytes = tx.consensus_encode().unwrap();
        assert!(proposal.verify_signed_raw_tx(&signed_bytes).is_ok());

        // Substituting destination scriptPubKey MUST be rejected (C-L16).
        let mut bad_dest = tx.clone();
        bad_dest.vout[0].script_pubkey = vec![0x76, 0xa9, 0x14, 9, 9, 9];
        assert!(proposal
            .verify_signed_raw_tx(&bad_dest.consensus_encode().unwrap())
            .is_err());

        // Modifying output amount MUST be rejected.
        let mut bad_val = tx.clone();
        bad_val.vout[0].value -= 1;
        assert!(proposal
            .verify_signed_raw_tx(&bad_val.consensus_encode().unwrap())
            .is_err());

        // Injecting an extra input or output MUST be rejected.
        let mut extra_out = tx.clone();
        extra_out.vout.push(TxOut {
            value: 1_000,
            script_pubkey: vec![0x6a],
        });
        assert!(proposal
            .verify_signed_raw_tx(&extra_out.consensus_encode().unwrap())
            .is_err());
    }

    #[test]
    fn ssp_vault_derives_from_hd_seed_by_default_and_blocks_m1_tofu_tamper_and_downgrade() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-ssp-m1-hd-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let mut wallet = crate::wallet::Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        wallet
            .encryptwallet("strong-ssp-m1-passphrase-1")
            .expect("encryptwallet");
        wallet
            .walletpassphrase("strong-ssp-m1-passphrase-1", 60)
            .expect("unlock");

        let expected_seed = wallet.derive_hd_ssp_seed().unwrap().unwrap();
        assert_eq!(expected_seed.len(), 32);
        let mut state =
            SspVaultState::load_or_create_with_wallet(&dir, None, &wallet).expect("create ssp");
        assert_eq!(state.master_seed_hex, hex_encode(&*expected_seed));
        assert_eq!(state.hd_fingerprint_hex, wallet.hd_fingerprint_hex());
        // M6: Debug formatting must never leak master_seed_hex.
        assert!(!format!("{state:?}").contains(&state.master_seed_hex));

        // L8: pending_tx_proposal tampering on disk must fail MAC verification.
        state.pending_tx_proposal = Some(SspPendingTxProposal {
            inputs: vec![("aa".repeat(32), 0)],
            outputs: vec![(100_000, "76a914".to_string())],
            version: 4,
            f_overwintered: true,
            version_group_id: 0x892f2085,
            lock_time: 0,
            expiry_height: 0,
            created_at: 100,
        });
        state
            .save_with_wallet(&dir, &wallet)
            .expect("save with proposal");
        let mut tampered_prop = SspVaultState::load(&dir).unwrap().unwrap();
        tampered_prop.pending_tx_proposal.as_mut().unwrap().outputs[0].0 = 999_999_999;
        assert!(tampered_prop.unseal_with_wallet(&wallet).is_err());

        // M1 TOFU flag tampering on disk must fail integrity MAC check.
        let mut on_disk = SspVaultState::load(&dir).unwrap().unwrap();
        assert!(on_disk.integrity_mac_hex.is_some());
        on_disk.wk_identity_confirmed = true;
        assert!(on_disk.unseal_with_wallet(&wallet).is_err());

        // M1 plaintext downgrade on disk must fail unseal.
        let attacker = SspVaultState::generate_new(None).unwrap();
        attacker.save(&dir).unwrap();
        assert!(SspVaultState::load_unsealed_with_wallet(&dir, &wallet).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssp_fluxnode_identity_key_external_flux_id_and_flux_message_sig_match_spec() {
        let state = SspVaultState::from_seed(&[0x33; 32], None).unwrap();

        // External FluxID (`m/48'/0'/0'/2'/11/0` P2PKH BTC address) matches private derivation.
        let flux_id = state.external_flux_id().expect("external flux id");
        assert!(flux_id.starts_with('1'));
        let master = ExtendedPrivKey::from_seed(&[0x33; 32]).unwrap();
        let priv_ext = master.derive_path("m/48'/0'/0'/2'/11/0").unwrap();
        assert_eq!(
            flux_id,
            btc_p2pkh_address(&priv_ext.public_key_bytes().unwrap())
        );

        // Node identity key (`m/48'/19167'/0'/0'/12/{idx}`) differs from collateral key `/0/{idx}`.
        let (node_sk, node_pk) = state.fluxnode_identity_key(0).expect("node key 0");
        let (coll_sk, coll_pk) = state.flux_signing_key(0, 0).expect("coll key 0");
        assert_ne!(node_pk, coll_pk);
        assert_ne!(node_sk.secret_bytes(), coll_sk.secret_bytes());
        let expected_node = master.derive_path("m/48'/19167'/0'/0'/12/0").unwrap();
        assert_eq!(node_pk, expected_node.public_key_bytes().unwrap());

        // Flux signed message uses Zelcash Signed Message magic and recovers exact pubkey.
        let sig_b64 = sign_flux_message("1733900000000claimphrase", &coll_sk);
        let sig_raw = BASE64_STANDARD.decode(sig_b64).unwrap();
        let recovered = fluxd_script::message::recover_signed_message_pubkey(
            &sig_raw,
            b"1733900000000claimphrase",
        )
        .expect("recover flux message");
        assert_eq!(recovered.as_slice(), coll_pk.as_slice());
    }
}
