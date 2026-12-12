//! Wallet-Integrated FluxNode Control & Delegate Manager (SSP-Compatible UX).
//!
//! Manages FluxNode collaterals owned by the local Standard (`t1...` P2PKH) and
//! SSP 2-of-2 Multisig (`t3...` P2SH) wallets directly inside the wallet data
//! directory (`fluxnodes.json`), eliminating external plaintext `fluxnode.conf`
//! editing:
//! - Automatic UTXO discovery across Standard and SSP 2-of-2 wallets for exact
//!   tier collateral amounts (`1,000` Cumulus, `12,500` Nimbus, `40,000` Stratus)
//!   and actively registered deterministic FluxNodes.
//! - Live local on-chain status computed directly from `ChainState` and `Mempool`
//!   (zero third-party API dependency, identical behavior under `--tor`).
//! - Separate operator keys in the wallet's custom key slot, with explicit
//!   SSP compatibility and deterministic identities for Standard nodes.
//! - Up to 4 named starting delegates with compressed secp256k1 pubkey validation,
//!   single-node `Start` and batch `Start All` v6 transactions (P2PKH & P2SH).
//! - Encrypted sidecar sealing (`enc:v1:...`) and DEK-bound HMAC-SHA256 integrity
//!   verification synchronized with `wallet.dat`.
//!
//! Locking invariant: every disk read-modify-write or wallet interaction obeys
//! the strict global lock order `pq_vault_lock -> ssp_vault_lock -> wallet`
//! using `crate::ssp::ssp_vault_lock()`.

mod operator_key;
use operator_key::KeyEdit;
pub(crate) use operator_key::{key_advice, key_source, NodeKeyUpdate};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use fluxd_chainstate::state::ChainState;
use fluxd_chainstate::validation::ValidationFlags;
use fluxd_consensus::constants::{FLUXNODE_DOS_REMOVE_AMOUNT, FLUXNODE_DOS_REMOVE_AMOUNT_V2};
use fluxd_consensus::params::{hash256_from_hex, ChainParams, Network};
use fluxd_consensus::upgrades::{network_upgrade_active, UpgradeIndex};
use fluxd_consensus::Hash256;
use fluxd_fluxnode::storage::{FluxnodeRecord, FluxnodeStatus};
use fluxd_primitives::address::script_pubkey_to_address;
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::{secret_key_to_wif, wif_to_secret_key};
use fluxd_script::standard::{classify_script_pubkey, ScriptType};
use fluxd_storage::KeyValueStore;
use secp256k1::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use zeroize::{Zeroize, Zeroizing};

use crate::coin_control::{classify_collateral, lookup_active_fluxnode, CollateralTier};
use crate::fee_estimator::FeeEstimator;
use crate::mempool::{Mempool, MempoolPolicy};
use crate::p2p::sanitize_terminal_text;
use crate::rpc::{
    build_fluxnode_start_tx, collect_wallet_utxos, fluxnode_start_blocked_reason,
    mempool_contains_fluxnode_outpoint, rpc_sendrawtransaction, FluxnodeConfEntry,
};
use crate::ssp::{hex_decode, hex_encode, SspFluxAddress, SspVaultState};
use crate::stats::{hash256_to_hex, MempoolMetrics};
use crate::wallet::{HdFluxnodeKeyLookup, StagedPrivateFile, Wallet};

pub const FLUXNODE_MANAGER_FILE_NAME: &str = "fluxnodes.json";
pub const FLUXNODE_STORE_VERSION: u32 = 1;
pub const MAX_MANAGED_FLUXNODES: usize = 256;
pub const MAX_NAMED_DELEGATES: usize = 4;
pub const MAX_DELEGATE_NAME_LEN: usize = 24;
pub const MAX_NODE_NAME_LEN: usize = 32;
pub const MAX_NODE_IP_LEN: usize = 64;
pub const COLLATERAL_MIN_CONFIRMATIONS: i32 = 100;
pub const STARTING_WINDOW_SECS: u64 = 20 * 60;

const FLUXNODE_STORE_SEAL_AAD: &[u8] = b"fluxd-fluxnode-store-v1";
const FLUXNODE_STORE_MAC_DOMAIN: &[u8] = b"fluxd-fluxnode-store-mac-v1";

/// The C++ getstartlist and getdoslist countdowns follow IsPONActive.
/// Actual DoS removal in chainstate follows the network upgrade instead.
pub(crate) fn status_windows(params: &ChainParams, height: i32) -> (i32, i32) {
    let expiration = params.consensus.fluxnode_start_expiration(height);
    let eligible = if params.consensus.pon_blocks_active(height) {
        FLUXNODE_DOS_REMOVE_AMOUNT_V2
    } else {
        FLUXNODE_DOS_REMOVE_AMOUNT
    };
    (expiration, eligible)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn default_store_version() -> u32 {
    FLUXNODE_STORE_VERSION
}

/// Validates an exact 64-character ASCII hexadecimal txid (rejecting short/padded or non-ASCII
/// strings) and returns `(Hash256, canonical_lowercase_hex)`.
pub fn parse_strict_txid_hex(input: &str) -> Result<(Hash256, String), String> {
    let trimmed = input.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid collateral txid (expected exactly 64 hex characters)".to_string());
    }
    let hash = hash256_from_hex(trimmed)
        .map_err(|_| "invalid collateral txid (expected exactly 64 hex characters)".to_string())?;
    Ok((hash, hash256_to_hex(&hash)))
}

/// Validates a user-friendly FluxNode alias/name (1..=32 printable ASCII chars).
pub fn validate_node_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("node name cannot be empty".to_string());
    }
    if trimmed.len() > MAX_NODE_NAME_LEN {
        return Err(format!(
            "node name exceeds maximum length of {MAX_NODE_NAME_LEN} characters"
        ));
    }
    if !trimmed.is_ascii() || trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err("node name must contain printable ASCII characters only".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validates an optional node IP/host string (0..=64 printable ASCII, no whitespace).
pub fn validate_node_ip(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > MAX_NODE_IP_LEN {
        return Err(format!(
            "node IP exceeds maximum length of {MAX_NODE_IP_LEN} characters"
        ));
    }
    if !trimmed.is_ascii()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err("node IP must not contain whitespace or control characters".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validates a named delegate (`name` 1..=24 printable ASCII, `pubkey_hex` 33-byte compressed secp256k1).
pub fn validate_named_delegate(name: &str, pubkey_hex: &str) -> Result<NamedDelegate, String> {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return Err("delegate name cannot be empty".to_string());
    }
    if clean_name.len() > MAX_DELEGATE_NAME_LEN {
        return Err(format!(
            "delegate name exceeds maximum length of {MAX_DELEGATE_NAME_LEN} characters"
        ));
    }
    if !clean_name.is_ascii() || clean_name.bytes().any(|b| b.is_ascii_control()) {
        return Err("delegate name must contain printable ASCII characters only".to_string());
    }
    let clean_pk = pubkey_hex.trim().to_ascii_lowercase();
    let raw = hex_decode(&clean_pk)
        .map_err(|_| "delegate public key must be valid hex (66 hex chars)".to_string())?;
    if raw.len() != 33 {
        return Err(format!(
            "delegate public key must be a 33-byte compressed secp256k1 key (got {} bytes)",
            raw.len()
        ));
    }
    PublicKey::from_slice(&raw)
        .map_err(|_| "delegate public key is not a valid compressed secp256k1 point".to_string())?;
    Ok(NamedDelegate {
        name: clean_name.to_string(),
        pubkey_hex: clean_pk,
    })
}

/// Persistent named FluxNode starting delegate stored inside `fluxnodes.json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NamedDelegate {
    pub name: String,
    pub pubkey_hex: String,
}

/// Persistent wallet-local FluxNode metadata record stored inside `fluxnodes.json`.
///
/// Only stores operator-assigned metadata (`name`, optional `ip`, `last_start_ts`)
/// and an optional custom operator WIF (`custom_node_wif`, sealed as `enc:v1:...`
/// whenever the wallet is encrypted). By default, `custom_node_wif` is `None` and
/// the FluxNode identity key is derived deterministically from the wallet seed.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManagedFluxnodeRecord {
    /// Display-order hex transaction ID of the collateral UTXO.
    pub txid: String,
    /// Output index of the collateral UTXO.
    pub vout: u32,
    /// Operator-assigned friendly name for this FluxNode.
    pub name: String,
    /// Optional IP/host recorded by operator (live on-chain IP overrides when confirmed).
    #[serde(default)]
    pub ip: String,
    /// Optional custom `fluxnodeprivkey` WIF override (sealed with wallet DEK when encrypted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_node_wif: Option<String>,
    /// Unix timestamp of the most recent local `START` broadcast (for 20-minute `STARTING` window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_ts: Option<u64>,
    /// 8-hex fingerprint of the wallet HD seed that derived this Standard node's identity key,
    /// preventing silent identity-key drift if `encryptwallet` rotates an unbacked HD seed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hd_seed_fingerprint: Option<String>,
    /// True when this collateral belongs to the paired SSP 2-of-2 (`t3...`) wallet.
    #[serde(default)]
    pub is_ssp: bool,
}

impl std::fmt::Debug for ManagedFluxnodeRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedFluxnodeRecord")
            .field("txid", &self.txid)
            .field("vout", &self.vout)
            .field("name", &self.name)
            .field("ip", &self.ip)
            .field("has_custom_node_wif", &self.custom_node_wif.is_some())
            .field("last_start_ts", &self.last_start_ts)
            .field("hd_seed_fingerprint", &self.hd_seed_fingerprint)
            .field("is_ssp", &self.is_ssp)
            .finish()
    }
}

impl Drop for ManagedFluxnodeRecord {
    fn drop(&mut self) {
        if let Some(wif) = self.custom_node_wif.as_mut() {
            wif.zeroize();
        }
    }
}

impl ManagedFluxnodeRecord {
    pub fn outpoint(&self) -> Option<OutPoint> {
        let (hash, _) = parse_strict_txid_hex(&self.txid).ok()?;
        Some(OutPoint {
            hash,
            index: self.vout,
        })
    }
}

/// On-disk store persisted at `<data_dir>/fluxnodes.json` (`0o600` atomic writes).
#[derive(Clone, Serialize, Deserialize)]
pub struct FluxnodeManagerStore {
    #[serde(default = "default_store_version")]
    pub version: u32,
    #[serde(default)]
    pub nodes: Vec<ManagedFluxnodeRecord>,
    #[serde(default)]
    pub delegates: Vec<NamedDelegate>,
    /// DEK-derived HMAC-SHA256 tag authenticating nodes, sealed keys, and delegates against
    /// tampering or downgrade when the wallet is encrypted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity_mac_hex: Option<String>,
}

impl Default for FluxnodeManagerStore {
    fn default() -> Self {
        Self {
            version: FLUXNODE_STORE_VERSION,
            nodes: Vec::new(),
            delegates: Vec::new(),
            integrity_mac_hex: None,
        }
    }
}

impl std::fmt::Debug for FluxnodeManagerStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FluxnodeManagerStore")
            .field("version", &self.version)
            .field("nodes_count", &self.nodes.len())
            .field("delegates_count", &self.delegates.len())
            .field("has_integrity_mac", &self.integrity_mac_hex.is_some())
            .finish()
    }
}

impl FluxnodeManagerStore {
    pub fn path_for(data_dir: &Path) -> PathBuf {
        data_dir.join(FLUXNODE_MANAGER_FILE_NAME)
    }

    pub fn load(data_dir: &Path) -> Result<Option<Self>, String> {
        Self::load_from_path(&Self::path_for(data_dir))
    }

    pub fn load_from_path(path: &Path) -> Result<Option<Self>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = Zeroizing::new(
            fs::read_to_string(path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?,
        );
        let store: Self =
            serde_json::from_str(&raw).map_err(|e| format!("invalid {}: {e}", path.display()))?;
        Ok(Some(store))
    }

    /// Loads non-secret metadata even if the wallet is locked; strips any custom WIF ciphertexts
    /// or plaintext values from the returned snapshot and validates/sanitizes all records so
    /// untrusted/edited files can never panic UI rendering or inject control escapes.
    pub fn load_metadata_readonly(data_dir: &Path) -> Result<Self, String> {
        let Some(mut store) = Self::load(data_dir)? else {
            return Ok(Self::default());
        };
        store
            .nodes
            .retain(|n| parse_strict_txid_hex(&n.txid).is_ok());
        store.nodes.truncate(MAX_MANAGED_FLUXNODES);
        for node in &mut store.nodes {
            node.name = sanitize_terminal_text(&node.name);
            node.ip = sanitize_terminal_text(&node.ip);
            if let Some(wif) = node.custom_node_wif.as_mut() {
                wif.zeroize();
                *wif = "<redacted>".to_string();
            }
        }
        let mut clean_delegates =
            Vec::with_capacity(store.delegates.len().min(MAX_NAMED_DELEGATES));
        for del in store.delegates.drain(..) {
            if clean_delegates.len() >= MAX_NAMED_DELEGATES {
                break;
            }
            if let Ok(valid) = validate_named_delegate(&del.name, &del.pubkey_hex) {
                if !clean_delegates
                    .iter()
                    .any(|d: &NamedDelegate| d.pubkey_hex == valid.pubkey_hex)
                {
                    clean_delegates.push(valid);
                }
            }
        }
        store.delegates = clean_delegates;
        Ok(store)
    }

    pub fn is_sealed(&self) -> bool {
        self.nodes.iter().any(|n| {
            n.custom_node_wif
                .as_deref()
                .is_some_and(|w| w.starts_with("enc:v1:"))
        })
    }

    pub fn has_unsealed_secrets(&self) -> bool {
        self.nodes.iter().any(|n| {
            n.custom_node_wif
                .as_deref()
                .is_some_and(|w| !w.is_empty() && !w.starts_with("enc:v1:"))
        })
    }

    fn canonical_mac_payload(&self) -> Result<Vec<u8>, String> {
        #[derive(Serialize)]
        struct MacView<'a> {
            version: u32,
            nodes: &'a [ManagedFluxnodeRecord],
            delegates: &'a [NamedDelegate],
        }
        serde_json::to_vec(&MacView {
            version: self.version,
            nodes: &self.nodes,
            delegates: &self.delegates,
        })
        .map_err(|e| format!("failed to serialize fluxnode store MAC payload: {e}"))
    }

    fn verify_integrity_mac_bytes(
        &self,
        expected_mac: [u8; 32],
        require_mac: bool,
    ) -> Result<(), String> {
        let Some(mac_hex) = self.integrity_mac_hex.as_deref() else {
            if require_mac {
                return Err(
                    "fluxnodes.json is missing its integrity MAC while wallet is sealed; possible tampering or downgrade"
                        .to_string(),
                );
            }
            return Ok(());
        };
        let raw = hex_decode(mac_hex)
            .map_err(|_| "fluxnodes.json has malformed integrity_mac_hex".to_string())?;
        let actual: [u8; 32] = raw
            .try_into()
            .map_err(|_| "fluxnodes.json integrity_mac_hex has invalid length".to_string())?;
        if !crate::hd_wallet::ct_eq_32(&actual, &expected_mac) {
            return Err(
                "fluxnodes.json failed integrity MAC verification; possible tampering or corruption"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn seal_secrets_with_key(
        &mut self,
        network: Network,
        key: &[u8; 32],
    ) -> Result<(), String> {
        for node in &mut self.nodes {
            if let Some(wif) = node.custom_node_wif.as_mut() {
                if !wif.is_empty() && !wif.starts_with("enc:v1:") {
                    let ct = Wallet::seal_secret_with_key(
                        network,
                        key,
                        FLUXNODE_STORE_SEAL_AAD,
                        wif.as_bytes(),
                    )
                    .map_err(|e| e.to_string())?;
                    wif.zeroize();
                    *wif = ct;
                }
            }
        }
        let payload = self.canonical_mac_payload()?;
        let mac =
            Wallet::compute_sidecar_mac_with_key(network, key, FLUXNODE_STORE_MAC_DOMAIN, &payload);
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
            let expected = Wallet::compute_sidecar_mac_with_key(
                network,
                key,
                FLUXNODE_STORE_MAC_DOMAIN,
                &payload,
            );
            self.verify_integrity_mac_bytes(expected, false)?;
        }
        for node in &mut self.nodes {
            if let Some(wif) = node.custom_node_wif.as_mut() {
                if wif.starts_with("enc:v1:") {
                    let pt =
                        Wallet::unseal_secret_with_key(network, key, FLUXNODE_STORE_SEAL_AAD, wif)
                            .map_err(|e| e.to_string())?;
                    *wif = String::from_utf8(pt).map_err(|err| {
                        err.into_bytes().zeroize();
                        "invalid utf8 in sealed fluxnode custom WIF".to_string()
                    })?;
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn unseal_with_wallet(&mut self, wallet: &Wallet) -> Result<(), String> {
        if wallet.is_encrypted() {
            if wallet.sidecars_sealed() && self.has_unsealed_secrets() {
                return Err(
                    "fluxnodes.json contains unsealed plaintext keys while wallet is sealed; possible downgrade or tampering"
                        .to_string(),
                );
            }
            if self.integrity_mac_hex.is_some() || wallet.sidecars_sealed() {
                let payload = self.canonical_mac_payload()?;
                let expected = wallet
                    .compute_sidecar_mac(FLUXNODE_STORE_MAC_DOMAIN, &payload)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "wallet is locked".to_string())?;
                self.verify_integrity_mac_bytes(expected, wallet.sidecars_sealed())?;
            }
        }
        if !self.is_sealed() {
            self.integrity_mac_hex = None;
            return Ok(());
        }
        for node in &mut self.nodes {
            if let Some(wif) = node.custom_node_wif.as_mut() {
                if wif.starts_with("enc:v1:") {
                    let pt = wallet
                        .unseal_external_secret(FLUXNODE_STORE_SEAL_AAD, wif)
                        .map_err(|e| e.to_string())?;
                    *wif = String::from_utf8(pt).map_err(|err| {
                        err.into_bytes().zeroize();
                        "invalid utf8 in sealed fluxnode custom WIF".to_string()
                    })?;
                }
            }
        }
        self.integrity_mac_hex = None;
        Ok(())
    }

    pub fn load_unsealed_with_wallet(data_dir: &Path, wallet: &Wallet) -> Result<Self, String> {
        let Some(mut store) = Self::load(data_dir)? else {
            return Ok(Self::default());
        };
        if store.is_sealed() || wallet.is_encrypted() {
            store.unseal_with_wallet(wallet)?;
        }
        Ok(store)
    }

    pub fn save_with_wallet(&self, data_dir: &Path, wallet: &Wallet) -> Result<(), String> {
        if !wallet.is_encrypted() {
            return self.save(data_dir);
        }
        wallet.require_unlocked_ref().map_err(|e| e.to_string())?;
        let mut sealed = self.clone();
        for node in &mut sealed.nodes {
            if let Some(wif) = node.custom_node_wif.as_mut() {
                if !wif.is_empty() && !wif.starts_with("enc:v1:") {
                    if let Some(ct) = wallet
                        .seal_external_secret(FLUXNODE_STORE_SEAL_AAD, wif.as_bytes())
                        .map_err(|e| e.to_string())?
                    {
                        wif.zeroize();
                        *wif = ct;
                    }
                }
            }
        }
        let payload = sealed.canonical_mac_payload()?;
        if let Some(mac) = wallet
            .compute_sidecar_mac(FLUXNODE_STORE_MAC_DOMAIN, &payload)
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
        let json = Zeroizing::new(
            serde_json::to_string_pretty(self)
                .map_err(|e| format!("failed to serialize fluxnode store: {e}"))?,
        );
        crate::wallet::write_private_file_atomic(&path, json.as_bytes())
            .map_err(|e| format!("failed to commit {}: {e}", path.display()))?;
        Ok(())
    }

    pub fn find_by_outpoint(&self, txid: &str, vout: u32) -> Option<&ManagedFluxnodeRecord> {
        self.nodes
            .iter()
            .find(|n| n.txid.eq_ignore_ascii_case(txid) && n.vout == vout)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_node(
        &mut self,
        txid: &str,
        vout: u32,
        name: &str,
        ip: Option<&str>,
        custom_node_wif: Option<Option<Zeroizing<String>>>,
        network: Network,
        is_ssp: bool,
        hd_seed_fingerprint: Option<String>,
    ) -> Result<ManagedFluxnodeRecord, String> {
        let change = match custom_node_wif {
            None => NodeKeyUpdate::Keep,
            Some(None) => NodeKeyUpdate::Clear,
            Some(Some(raw)) => NodeKeyUpdate::Import(raw),
        };
        self.configure_node(
            txid,
            vout,
            name,
            ip,
            change,
            network,
            is_ssp,
            hd_seed_fingerprint,
        )
    }

    pub(crate) fn configure_node(
        &mut self,
        txid: &str,
        vout: u32,
        name: &str,
        ip: Option<&str>,
        key_update: NodeKeyUpdate,
        network: Network,
        is_ssp: bool,
        hd_seed_fingerprint: Option<String>,
    ) -> Result<ManagedFluxnodeRecord, String> {
        let (_hash, norm_txid) = parse_strict_txid_hex(txid)?;
        let clean_name = validate_node_name(name)?;
        let clean_ip = match ip {
            Some(raw_ip) => Some(validate_node_ip(raw_ip)?),
            None => None,
        };

        // Enforce case-insensitive unique names across distinct outpoints.
        if self.nodes.iter().any(|existing| {
            !(existing.txid.eq_ignore_ascii_case(&norm_txid) && existing.vout == vout)
                && existing.name.eq_ignore_ascii_case(&clean_name)
        }) {
            return Err(format!("another FluxNode is already named '{clean_name}'"));
        }

        let key_edit =
            key_update.resolve(self.find_by_outpoint(&norm_txid, vout), network, is_ssp)?;

        if let Some(existing) = self
            .nodes
            .iter_mut()
            .find(|n| n.txid.eq_ignore_ascii_case(&norm_txid) && n.vout == vout)
        {
            existing.name = clean_name;
            if let Some(next_ip) = clean_ip {
                existing.ip = next_ip;
            }
            if is_ssp {
                existing.is_ssp = true;
                existing.hd_seed_fingerprint = None;
            } else if existing.hd_seed_fingerprint.is_none() {
                existing.hd_seed_fingerprint = hd_seed_fingerprint.clone();
            }
            if let KeyEdit::Set(next_wif) = key_edit {
                let clearing_custom = next_wif.is_none() && existing.custom_node_wif.is_some();
                if let Some(old) = existing.custom_node_wif.as_mut() {
                    old.zeroize();
                }
                existing.custom_node_wif = next_wif.map(|w| (*w).clone());
                if clearing_custom && !existing.is_ssp {
                    // Explicitly clearing a custom key binds deterministic derivation to the active HD seed.
                    existing.hd_seed_fingerprint = hd_seed_fingerprint;
                }
            }
            return Ok(existing.clone());
        }

        if self.nodes.len() >= MAX_MANAGED_FLUXNODES {
            return Err(format!(
                "maximum of {MAX_MANAGED_FLUXNODES} managed FluxNodes reached"
            ));
        }

        let record = ManagedFluxnodeRecord {
            txid: norm_txid,
            vout,
            name: clean_name,
            ip: clean_ip.unwrap_or_default(),
            custom_node_wif: match key_edit {
                KeyEdit::Set(Some(key)) => Some((*key).clone()),
                _ => None,
            },
            last_start_ts: None,
            hd_seed_fingerprint: if is_ssp { None } else { hd_seed_fingerprint },
            is_ssp,
        };
        self.nodes.push(record.clone());
        Ok(record)
    }

    pub fn remove_node_by_target(&mut self, target: &str) -> Result<ManagedFluxnodeRecord, String> {
        let trimmed = target.trim();
        let idx = if let Some((txid, vout)) = parse_outpoint_target(trimmed) {
            self.nodes
                .iter()
                .position(|n| n.txid.eq_ignore_ascii_case(&txid) && n.vout == vout)
        } else {
            self.nodes
                .iter()
                .position(|n| n.name.eq_ignore_ascii_case(trimmed))
        };
        let Some(pos) = idx else {
            return Err(format!(
                "managed FluxNode '{trimmed}' not found in wallet store"
            ));
        };
        Ok(self.nodes.remove(pos))
    }

    pub fn set_delegates(
        &mut self,
        delegates: Vec<(String, String)>,
    ) -> Result<Vec<NamedDelegate>, String> {
        if delegates.len() > MAX_NAMED_DELEGATES {
            return Err(format!(
                "maximum of {MAX_NAMED_DELEGATES} delegates allowed (got {})",
                delegates.len()
            ));
        }
        let mut validated = Vec::with_capacity(delegates.len());
        let mut seen_names: HashSet<String> = HashSet::new();
        let mut seen_pks: HashSet<String> = HashSet::new();
        for (name, pk) in delegates {
            let item = validate_named_delegate(&name, &pk)?;
            let name_lc = item.name.to_ascii_lowercase();
            if !seen_names.insert(name_lc) {
                return Err(format!("duplicate delegate name '{}'", item.name));
            }
            if !seen_pks.insert(item.pubkey_hex.clone()) {
                return Err(format!("duplicate delegate public key for '{}'", item.name));
            }
            validated.push(item);
        }
        self.delegates = validated.clone();
        Ok(validated)
    }

    pub fn add_delegate(&mut self, name: &str, pubkey_hex: &str) -> Result<NamedDelegate, String> {
        if self.delegates.len() >= MAX_NAMED_DELEGATES {
            return Err(format!(
                "maximum of {MAX_NAMED_DELEGATES} delegates already configured"
            ));
        }
        let item = validate_named_delegate(name, pubkey_hex)?;
        if self
            .delegates
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(&item.name))
        {
            return Err(format!("delegate '{}' already exists", item.name));
        }
        if self
            .delegates
            .iter()
            .any(|d| d.pubkey_hex.eq_ignore_ascii_case(&item.pubkey_hex))
        {
            return Err("a delegate with that public key already exists".to_string());
        }
        self.delegates.push(item.clone());
        Ok(item)
    }

    pub fn remove_delegate(&mut self, name_or_pubkey: &str) -> Result<NamedDelegate, String> {
        let trimmed = name_or_pubkey.trim();
        let Some(pos) = self.delegates.iter().position(|d| {
            d.name.eq_ignore_ascii_case(trimmed) || d.pubkey_hex.eq_ignore_ascii_case(trimmed)
        }) else {
            return Err(format!("delegate '{trimmed}' not found"));
        };
        Ok(self.delegates.remove(pos))
    }

    pub fn mark_started(&mut self, txid: &str, vout: u32, ts: u64) {
        if let Some(node) = self
            .nodes
            .iter_mut()
            .find(|n| n.txid.eq_ignore_ascii_case(txid) && n.vout == vout)
        {
            node.last_start_ts = Some(ts);
        }
    }
}

/// Returns `true` if `<data_dir>/fluxnodes.json` exists and contains at least one saved node.
/// Used by `wallet.encryptwallet` to guarantee pre-encryption HD seeds are retained when rotating.
pub fn has_populated_nodes(data_dir: &Path) -> bool {
    FluxnodeManagerStore::load(data_dir)
        .ok()
        .flatten()
        .is_some_and(|store| !store.nodes.is_empty())
}

/// Wallet-sidecar encryption hook invoked atomically during `wallet.encryptwallet`.
///
/// When `encryptwallet` rotates an unbacked HD seed (`rotated_old_hd_fp = Some(old_fp)`), any
/// saved non-SSP node without a custom WIF or pinned seed fingerprint is pinned to `old_fp` so
/// its deterministic `fluxnodeprivkey` continues resolving from the retained retired HD seed.
pub fn stage_encrypt_fluxnode_store_unlocked(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
    rotated_old_hd_fp: Option<&str>,
) -> Result<Option<StagedPrivateFile>, String> {
    let Some(mut store) = FluxnodeManagerStore::load(data_dir)? else {
        return Ok(None);
    };
    if let Some(old_fp) = rotated_old_hd_fp.filter(|s| !s.is_empty()) {
        for node in &mut store.nodes {
            if !node.is_ssp && node.custom_node_wif.is_none() && node.hd_seed_fingerprint.is_none()
            {
                node.hd_seed_fingerprint = Some(old_fp.to_string());
            }
        }
    }
    store.seal_secrets_with_key(network, key)?;
    let json = Zeroizing::new(
        serde_json::to_string_pretty(&store)
            .map_err(|e| format!("failed to serialize fluxnode store: {e}"))?,
    );
    let path = FluxnodeManagerStore::path_for(data_dir);
    let staged = StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

/// Wallet-sidecar re-encryption hook invoked atomically during DEK rotation or v17 upgrade.
pub fn stage_reencrypt_fluxnode_store_unlocked(
    data_dir: &Path,
    network: Network,
    old_key: &[u8; 32],
    new_key: &[u8; 32],
    require_sealed: bool,
) -> Result<Option<StagedPrivateFile>, String> {
    let Some(mut store) = FluxnodeManagerStore::load(data_dir)? else {
        return Ok(None);
    };
    if require_sealed && (store.has_unsealed_secrets() || store.integrity_mac_hex.is_none()) {
        return Err(
            "fluxnodes.json is unsealed or missing integrity MAC while wallet sidecars are sealed; refusing to re-encrypt possible downgrade"
                .to_string(),
        );
    }
    store.unseal_secrets_with_key(network, old_key)?;
    store.seal_secrets_with_key(network, new_key)?;
    let json = Zeroizing::new(
        serde_json::to_string_pretty(&store)
            .map_err(|e| format!("failed to serialize fluxnode store: {e}"))?,
    );
    let path = FluxnodeManagerStore::path_for(data_dir);
    let staged = StagedPrivateFile::stage(&path, json.as_bytes())
        .map_err(|e| format!("failed to stage {}: {e}", path.display()))?;
    Ok(Some(staged))
}

/// Verifies `fluxnodes.json` sealing and DEK-bound MAC on wallet unlock.
pub fn verify_sealed_fluxnode_store_with_key(
    data_dir: &Path,
    network: Network,
    key: &[u8; 32],
) -> Result<(), String> {
    let Some(store) = FluxnodeManagerStore::load(data_dir)? else {
        return Ok(());
    };
    if store.has_unsealed_secrets() {
        return Err(
            "fluxnodes.json contains unsealed plaintext keys while wallet sidecars are sealed; possible downgrade or tampering"
                .to_string(),
        );
    }
    let payload = store.canonical_mac_payload()?;
    let expected =
        Wallet::compute_sidecar_mac_with_key(network, key, FLUXNODE_STORE_MAC_DOMAIN, &payload);
    store.verify_integrity_mac_bytes(expected, true)
}

/// Ownership classification of a discovered FluxNode collateral UTXO.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FluxnodeOwnershipKind {
    StandardP2pkh,
    StandardP2sh,
    StandardWatchOnly,
    SspMultisig { type_index: u32, address_index: u32 },
    Unknown,
}

impl FluxnodeOwnershipKind {
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::StandardP2pkh => "Standard (t1)",
            Self::StandardP2sh => "Multisig (t3)",
            Self::StandardWatchOnly => "Watch-Only",
            Self::SspMultisig { .. } => "SSP 2-of-2 (t3)",
            Self::Unknown => "External",
        }
    }

    pub fn compact_badge(&self) -> &'static str {
        match self {
            Self::StandardP2pkh => "t1",
            Self::StandardP2sh => "P2SH",
            Self::StandardWatchOnly => "watch",
            Self::SspMultisig { .. } => "SSP",
            Self::Unknown => "ext",
        }
    }

    pub fn can_sign_start(&self) -> bool {
        matches!(
            self,
            Self::StandardP2pkh | Self::StandardP2sh | Self::SspMultisig { .. }
        )
    }

    pub fn requires_p2sh_nodes(&self) -> bool {
        matches!(self, Self::StandardP2sh | Self::SspMultisig { .. })
    }
}

/// Live local status of a managed FluxNode (computed 100% locally from `ChainState` + `Mempool`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ManagedFluxnodeStatus {
    Confirmed,
    Started,
    Starting,
    Dos { blocks_remaining: i32 },
    Offline,
    Immature { confirmations: i32 },
    Unassigned,
    Syncing,
    Spent,
}

impl ManagedFluxnodeStatus {
    pub fn label(&self) -> String {
        match self {
            Self::Confirmed => "CONFIRMED".to_string(),
            Self::Started => "STARTED".to_string(),
            Self::Starting => "STARTING".to_string(),
            Self::Dos { blocks_remaining } => format!("DOS ({blocks_remaining}b)"),
            Self::Offline => "OFFLINE".to_string(),
            Self::Immature { confirmations } => {
                format!("IMMATURE ({confirmations}/{COLLATERAL_MIN_CONFIRMATIONS})")
            }
            Self::Unassigned => "UNASSIGNED".to_string(),
            Self::Syncing => "SYNCING".to_string(),
            Self::Spent => "SPENT".to_string(),
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Started => "started",
            Self::Starting => "starting",
            Self::Dos { .. } => "dos",
            Self::Offline => "offline",
            Self::Immature { .. } => "immature",
            Self::Unassigned => "unassigned",
            Self::Syncing => "syncing",
            Self::Spent => "spent",
        }
    }
}

/// Discovered live view of a wallet-owned (or saved) FluxNode collateral.
/// Deliberately contains ZERO private keys or redeem script secrets.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredFluxnode {
    pub txid: String,
    pub vout: u32,
    pub name: Option<String>,
    pub tier: Option<CollateralTier>,
    pub amount_zat: i64,
    pub confirmations: i32,
    pub address: String,
    pub ownership: FluxnodeOwnershipKind,
    pub ip: String,
    pub status: ManagedFluxnodeStatus,
    pub can_start: bool,
    pub start_blocked_reason: Option<String>,
    pub has_custom_node_key: bool,
    pub deterministic_key_supported: bool,
    pub start_height: Option<u32>,
    pub confirmed_height: Option<u32>,
    pub last_confirmed_height: Option<u32>,
    pub last_paid_height: Option<u32>,
    pub on_chain_delegates_count: Option<usize>,
    pub last_start_ts: Option<u64>,
}

impl DiscoveredFluxnode {
    pub fn outpoint_str(&self) -> String {
        format!("{}:{}", self.txid, self.vout)
    }

    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("---")
    }

    pub fn tier_label(&self) -> &'static str {
        self.tier.map(CollateralTier::label).unwrap_or("Unknown")
    }
}

/// Complete live snapshot returned to TUI, RPC, and CLI (`listmanagedfluxnodes`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ManagedFluxnodesSnapshot {
    pub best_height: i32,
    pub chain_syncing: bool,
    pub pon_active: bool,
    pub p2sh_nodes_active: bool,
    pub nodes: Vec<DiscoveredFluxnode>,
    pub delegates: Vec<NamedDelegate>,
    /// Deduplicated spendable collateral addresses (`t1...` and `t3...`) suitable for Fusion PA claims.
    pub claimable_addresses: Vec<ClaimableAddressCandidate>,
}

impl ManagedFluxnodesSnapshot {
    pub(crate) fn delegates_active(&self) -> bool {
        self.pon_active && self.p2sh_nodes_active
    }

    pub(crate) fn startable_nodes(&self) -> impl Iterator<Item = &DiscoveredFluxnode> {
        self.nodes
            .iter()
            .filter(|n| n.can_start && n.name.is_some())
    }
}

/// A wallet-owned address eligible for Fusion Parallel Asset check/claim.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClaimableAddressCandidate {
    pub address: String,
    pub ownership: FluxnodeOwnershipKind,
    pub node_count: usize,
    pub label: String,
}

/// Non-secret VPS setup metadata returned when `getmanagedfluxnodesetupinfo` is called with
/// `reveal=false` (the default). Does not unlock the wallet or derive any private keys.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedFluxnodeSetupMetadata {
    pub txid: String,
    pub vout: u32,
    pub name: Option<String>,
    pub tier: Option<CollateralTier>,
    pub address: String,
    pub ownership: FluxnodeOwnershipKind,
    pub flux_id: Option<String>,
    pub has_custom_node_key: bool,
    pub key_source: &'static str,
    pub has_redeem_script: bool,
    pub revealed: bool,
}

/// Sensitive VPS setup information returned ONLY by explicit reveal (`getmanagedfluxnodesetupinfo`
/// with `reveal=true` / TUI `VPS Info` / CLI `nodes info --reveal`), zeroized on drop.
#[derive(Clone)]
pub struct ManagedFluxnodeSetupInfo {
    pub txid: String,
    pub vout: u32,
    pub name: Option<String>,
    pub tier: Option<CollateralTier>,
    pub address: String,
    pub ownership: FluxnodeOwnershipKind,
    pub flux_id: Option<String>,
    pub node_privkey_wif: Zeroizing<String>,
    pub node_pubkey_hex: String,
    pub key_source: &'static str,
    pub redeem_script_hex: Option<Zeroizing<String>>,
}

impl std::fmt::Debug for ManagedFluxnodeSetupInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedFluxnodeSetupInfo")
            .field("txid", &self.txid)
            .field("vout", &self.vout)
            .field("name", &self.name)
            .field("address", &self.address)
            .field("flux_id", &self.flux_id)
            .field("node_privkey_wif", &"<redacted>")
            .field("node_pubkey_hex", &self.node_pubkey_hex)
            .field("key_source", &self.key_source)
            .field("has_redeem_script", &self.redeem_script_hex.is_some())
            .finish()
    }
}

/// Per-node outcome of a `startmanagedfluxnode` or `startallmanagedfluxnodes` call.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagedStartOutcome {
    pub txid: String,
    pub vout: u32,
    pub name: String,
    pub tier: Option<CollateralTier>,
    pub started: bool,
    pub start_txid: Option<String>,
    pub delegates_used: Vec<String>,
    pub error: Option<String>,
}

/// Parses `"<64-hex-txid>:<vout>"` strictly into `(normalized_txid, vout)`.
pub fn parse_outpoint_target(input: &str) -> Option<(String, u32)> {
    let (tx_part, idx_part) = input.trim().split_once(':')?;
    let (_hash, norm_txid) = parse_strict_txid_hex(tx_part).ok()?;
    let vout = idx_part.trim().parse::<u32>().ok()?;
    Some((norm_txid, vout))
}

fn compute_dos_blocks_remaining(best_height: i32, record: &FluxnodeRecord, dos_remove: i32) -> i32 {
    let end = (record.start_height as i32).saturating_add(dos_remove);
    end.saturating_sub(best_height).max(0)
}

/// Discovers all wallet-owned Standard (`t1...`) and SSP 2-of-2 (`t3...`) FluxNode collaterals,
/// merges them with `fluxnodes.json`, and computes live local statuses from `ChainState` + `Mempool`.
///
/// Works even when the wallet is locked (reads only public scripts, xpubs, and non-secret metadata).
pub fn discover_managed_fluxnodes<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    chain_params: &ChainParams,
    data_dir: &Path,
) -> Result<ManagedFluxnodesSnapshot, String> {
    let tip = chainstate.best_block().map_err(|e| e.to_string())?;
    let best_height = tip.as_ref().map(|t| t.height).unwrap_or(0);
    let best_header_height = chainstate
        .best_header()
        .ok()
        .flatten()
        .map(|h| h.height)
        .unwrap_or(best_height);
    let chain_syncing = best_height == 0 || best_header_height.saturating_sub(best_height) > 20;
    let next_height = best_height.saturating_add(1);
    let pon_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::Pon,
    );
    let p2sh_nodes_active = network_upgrade_active(
        next_height,
        &chain_params.consensus.upgrades,
        UpgradeIndex::P2ShNodes,
    );
    let (expiration, dos_remove) = status_windows(chain_params, next_height);

    // Strict global lock order: ssp_vault_lock -> wallet, then drop BOTH before chainstate UTXO scans.
    let (
        store,
        ssp_addrs,
        wallet_scripts,
        spendable_scripts,
        p2sh_multisig_signable,
        wallet_has_hd,
    ) = {
        let _ssp_lock = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| "ssp vault lock poisoned".to_string())?;
        let store = FluxnodeManagerStore::load_metadata_readonly(data_dir)?;
        let ssp_addrs = match SspVaultState::load(data_dir)? {
            Some(vault) if vault.is_paired_flux() => {
                vault.derive_flux_all_addresses(chain_params.network)?
            }
            _ => Vec::new(),
        };
        let wallet_guard = wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        let all_scripts = wallet_guard
            .all_script_pubkeys_including_watchonly()
            .map_err(|e| e.to_string())?;
        let spendable_list = wallet_guard
            .all_script_pubkeys()
            .map_err(|e| e.to_string())?;
        let spendable_set: HashSet<Vec<u8>> = spendable_list.into_iter().collect();
        let p2sh_multisig: HashSet<Vec<u8>> = all_scripts
            .iter()
            .filter(|spk| {
                classify_script_pubkey(spk) == ScriptType::P2Sh
                    && wallet_guard.has_multisig_fluxnode_signer(spk)
            })
            .cloned()
            .collect();
        let has_hd = wallet_guard.has_hd_seed();
        (
            store,
            ssp_addrs,
            all_scripts,
            spendable_set,
            p2sh_multisig,
            has_hd,
        )
    };

    let mut ssp_by_script: HashMap<Vec<u8>, SspFluxAddress> = HashMap::new();
    let mut combined_scripts: Vec<Vec<u8>> =
        Vec::with_capacity(ssp_addrs.len() + wallet_scripts.len());
    for addr in ssp_addrs {
        combined_scripts.push(addr.script_pubkey.clone());
        ssp_by_script.insert(addr.script_pubkey.clone(), addr);
    }
    for script in wallet_scripts {
        if !ssp_by_script.contains_key(&script) {
            combined_scripts.push(script);
        }
    }
    combined_scripts.sort();
    combined_scripts.dedup();

    let utxos = collect_wallet_utxos(chainstate, mempool, &combined_scripts, true)
        .map_err(|e| e.message().to_string())?;

    let now = now_secs();
    let mut discovered_by_outpoint: HashMap<OutPoint, DiscoveredFluxnode> = HashMap::new();

    for utxo in utxos {
        let on_chain = chainstate
            .fluxnode_record(&utxo.outpoint)
            .map_err(|e| e.to_string())?;
        let active_info = on_chain
            .as_ref()
            .map(|rec| crate::coin_control::ActiveFluxNodeInfo {
                tier: CollateralTier::from_tier_code(rec.tier),
                status: rec.status,
            });
        let Some(coll_kind) = classify_collateral(utxo.value, active_info) else {
            continue;
        };
        let tier = coll_kind.tier();
        let txid_hex = hash256_to_hex(&utxo.outpoint.hash);
        let vout = utxo.outpoint.index;
        let saved = store.find_by_outpoint(&txid_hex, vout);

        let (address, ownership, deterministic_key_supported) =
            if let Some(ssp) = ssp_by_script.get(&utxo.script_pubkey) {
                (
                    ssp.address.clone(),
                    FluxnodeOwnershipKind::SspMultisig {
                        type_index: ssp.type_index,
                        address_index: ssp.address_index,
                    },
                    saved.is_some_and(|node| node.is_ssp),
                )
            } else {
                let addr = script_pubkey_to_address(&utxo.script_pubkey, chain_params.network)
                    .unwrap_or_else(|| "unknown".to_string());
                match classify_script_pubkey(&utxo.script_pubkey) {
                    ScriptType::P2Pkh => {
                        if spendable_scripts.contains(&utxo.script_pubkey) {
                            (addr, FluxnodeOwnershipKind::StandardP2pkh, wallet_has_hd)
                        } else {
                            (addr, FluxnodeOwnershipKind::StandardWatchOnly, false)
                        }
                    }
                    ScriptType::P2Sh => {
                        if p2sh_multisig_signable.contains(&utxo.script_pubkey) {
                            (addr, FluxnodeOwnershipKind::StandardP2sh, wallet_has_hd)
                        } else {
                            (addr, FluxnodeOwnershipKind::StandardWatchOnly, false)
                        }
                    }
                    _ => (addr, FluxnodeOwnershipKind::StandardWatchOnly, false),
                }
            };

        let in_mempool_start = {
            let guard = mempool
                .lock()
                .map_err(|_| "mempool lock poisoned".to_string())?;
            mempool_contains_fluxnode_outpoint(&guard, &utxo.outpoint)
        };

        let recent_start = saved
            .and_then(|s| s.last_start_ts)
            .is_some_and(|ts| now.saturating_sub(ts) < STARTING_WINDOW_SECS);

        let name = saved.map(|s| s.name.clone()).filter(|n| !n.is_empty());
        let has_custom_node_key = saved.is_some_and(|s| s.custom_node_wif.is_some());
        let saved_ip = saved.map(|s| s.ip.clone()).unwrap_or_default();

        // Authorizations survive expiry of the node record. An unreadable delegate
        // index must not be mistaken for an empty list when reviewing a START.
        let on_chain_delegates_count = chainstate
            .fluxnode_delegates(&utxo.outpoint)
            .map_err(|e| e.to_string())?
            .map(|d| d.delegate_starting_keys.len());
        let (status, ip) = if let Some(rec) = on_chain.as_ref() {
            let live_ip = sanitize_terminal_text(&rec.ip);
            let display_ip = if !live_ip.is_empty() {
                live_ip
            } else {
                saved_ip
            };
            let st = match rec.status {
                FluxnodeStatus::Confirmed => ManagedFluxnodeStatus::Confirmed,
                FluxnodeStatus::Started => ManagedFluxnodeStatus::Started,
                FluxnodeStatus::DosProtection => ManagedFluxnodeStatus::Dos {
                    blocks_remaining: compute_dos_blocks_remaining(best_height, rec, dos_remove),
                },
            };
            (st, display_ip)
        } else if in_mempool_start || recent_start {
            (ManagedFluxnodeStatus::Starting, saved_ip)
        } else if name.is_none() {
            (ManagedFluxnodeStatus::Unassigned, saved_ip)
        } else if utxo.confirmations < COLLATERAL_MIN_CONFIRMATIONS {
            (
                ManagedFluxnodeStatus::Immature {
                    confirmations: utxo.confirmations.max(0),
                },
                saved_ip,
            )
        } else {
            (ManagedFluxnodeStatus::Offline, saved_ip)
        };

        let start_blocked_reason = if let Some(rec) = on_chain.as_ref() {
            fluxnode_start_blocked_reason(best_height, rec, expiration, dos_remove)
                .map(ToString::to_string)
        } else if in_mempool_start {
            Some(
                "Mempool already contains a pending FluxNode START for this collateral".to_string(),
            )
        } else if !ownership.can_sign_start() {
            Some("Watch-only or unsupported script collateral cannot sign a FluxNode START transaction".to_string())
        } else if ownership.requires_p2sh_nodes() && !p2sh_nodes_active {
            Some("P2SH FluxNodes are not active at current chain height".to_string())
        } else if name.is_none() {
            Some("Set up and name this node first before starting".to_string())
        } else if utxo.confirmations < COLLATERAL_MIN_CONFIRMATIONS {
            Some(format!(
                "Collateral needs {} confirmations (currently {})",
                COLLATERAL_MIN_CONFIRMATIONS,
                utxo.confirmations.max(0)
            ))
        } else if !has_custom_node_key && !deterministic_key_supported {
            Some(
                if matches!(ownership, FluxnodeOwnershipKind::SspMultisig { .. }) {
                    operator_key::CHOOSE.to_string()
                } else {
                    "Legacy wallet has no HD seed; set a custom FluxNode key in Setup or upgrade to HD seed".to_string()
                },
            )
        } else {
            None
        };

        let can_start =
            start_blocked_reason.is_none() && matches!(status, ManagedFluxnodeStatus::Offline);

        discovered_by_outpoint.insert(
            utxo.outpoint.clone(),
            DiscoveredFluxnode {
                txid: txid_hex,
                vout,
                name,
                tier,
                amount_zat: utxo.value,
                confirmations: utxo.confirmations,
                address,
                ownership,
                ip,
                status,
                can_start,
                start_blocked_reason,
                has_custom_node_key,
                deterministic_key_supported,
                start_height: on_chain.as_ref().map(|r| r.start_height),
                confirmed_height: on_chain
                    .as_ref()
                    .map(|r| r.confirmed_height)
                    .filter(|h| *h > 0),
                last_confirmed_height: on_chain
                    .as_ref()
                    .map(|r| r.last_confirmed_height)
                    .filter(|h| *h > 0),
                last_paid_height: on_chain
                    .as_ref()
                    .map(|r| r.last_paid_height)
                    .filter(|h| *h > 0),
                on_chain_delegates_count,
                last_start_ts: saved.and_then(|s| s.last_start_ts),
            },
        );
    }

    // Include any saved records whose collateral UTXO was not found in the active UTXO view.
    // While the node is still syncing (or at height 0 during reindex/IBD), report `Syncing`
    // instead of `Spent` so operators are never misled into deleting valid saved nodes.
    for saved in &store.nodes {
        let Some(op) = saved.outpoint() else {
            continue;
        };
        if discovered_by_outpoint.contains_key(&op) {
            continue;
        }
        let (missing_status, missing_reason) = if chain_syncing {
            (
                ManagedFluxnodeStatus::Syncing,
                "Chain is still syncing; collateral status will update once synced".to_string(),
            )
        } else {
            (
                ManagedFluxnodeStatus::Spent,
                "Collateral UTXO is spent or no longer present in wallet".to_string(),
            )
        };
        discovered_by_outpoint.insert(
            op,
            DiscoveredFluxnode {
                txid: saved.txid.clone(),
                vout: saved.vout,
                name: Some(saved.name.clone()),
                tier: None,
                amount_zat: 0,
                confirmations: 0,
                address: String::new(),
                ownership: FluxnodeOwnershipKind::Unknown,
                ip: saved.ip.clone(),
                status: missing_status,
                can_start: false,
                start_blocked_reason: Some(missing_reason),
                has_custom_node_key: saved.custom_node_wif.is_some(),
                deterministic_key_supported: false,
                start_height: None,
                confirmed_height: None,
                last_confirmed_height: None,
                last_paid_height: None,
                on_chain_delegates_count: None,
                last_start_ts: saved.last_start_ts,
            },
        );
    }

    let mut nodes: Vec<DiscoveredFluxnode> = discovered_by_outpoint.into_values().collect();
    nodes.sort_by(|a, b| {
        let a_named = a.name.is_some();
        let b_named = b.name.is_some();
        b_named
            .cmp(&a_named)
            .then_with(|| {
                a.display_name()
                    .to_ascii_lowercase()
                    .cmp(&b.display_name().to_ascii_lowercase())
            })
            .then_with(|| a.txid.cmp(&b.txid))
            .then_with(|| a.vout.cmp(&b.vout))
    });

    // Collect deduplicated claimable collateral addresses for Fusion Parallel Asset claims.
    let mut addr_counts: BTreeMap<String, (FluxnodeOwnershipKind, usize, Vec<String>)> =
        BTreeMap::new();
    for node in &nodes {
        if node.address.is_empty() || !node.ownership.can_sign_start() {
            continue;
        }
        let entry = addr_counts
            .entry(node.address.clone())
            .or_insert_with(|| (node.ownership.clone(), 0, Vec::new()));
        entry.1 += 1;
        if let Some(name) = node.name.as_ref() {
            entry.2.push(name.clone());
        }
    }
    let claimable_addresses: Vec<ClaimableAddressCandidate> = addr_counts
        .into_iter()
        .map(|(address, (ownership, node_count, names))| {
            let label = if names.is_empty() {
                format!(
                    "{} ({node_count} node{})",
                    ownership.short_label(),
                    if node_count == 1 { "" } else { "s" }
                )
            } else {
                format!("{} · {}", ownership.compact_badge(), names.join(", "))
            };
            ClaimableAddressCandidate {
                address,
                ownership,
                node_count,
                label,
            }
        })
        .collect();

    Ok(ManagedFluxnodesSnapshot {
        best_height,
        chain_syncing,
        pon_active,
        p2sh_nodes_active,
        nodes,
        delegates: store.delegates,
        claimable_addresses,
    })
}

/// Resolves a node target (`name` or `"<txid>:<vout>"`) against a discovered snapshot.
pub fn find_discovered_node<'a>(
    snapshot: &'a ManagedFluxnodesSnapshot,
    target: &str,
) -> Option<&'a DiscoveredFluxnode> {
    let trimmed = target.trim();
    if let Some((txid, vout)) = parse_outpoint_target(trimmed) {
        snapshot
            .nodes
            .iter()
            .find(|n| n.txid.eq_ignore_ascii_case(&txid) && n.vout == vout)
    } else {
        snapshot.nodes.iter().find(|n| {
            n.name
                .as_deref()
                .is_some_and(|name| name.eq_ignore_ascii_case(trimmed))
        })
    }
}

/// Resolves the operator `fluxnodeprivkey` WIF, its compressed pubkey hex, key source label,
/// optional SSP FluxID, optional P2SH `redeemScript`, and ownership classification for a specific
/// collateral outpoint. Deliberately does NOT derive the collateral spending key (L12).
///
/// Caller MUST hold `ssp_vault_lock` and `wallet` (strict order `ssp_vault_lock -> wallet`).
fn resolve_node_identity_unlocked(
    outpoint: &OutPoint,
    utxo_script_pubkey: &[u8],
    store: &FluxnodeManagerStore,
    ssp_vault: Option<&SspVaultState>,
    wallet: &Wallet,
    network: Network,
) -> Result<
    (
        Zeroizing<String>,
        String,
        &'static str,
        Option<String>,
        Option<Vec<u8>>,
        FluxnodeOwnershipKind,
    ),
    String,
> {
    if wallet.is_encrypted() {
        wallet.require_unlocked_ref().map_err(|e| e.to_string())?;
    }

    let txid_hex = hash256_to_hex(&outpoint.hash);
    let saved = store.find_by_outpoint(&txid_hex, outpoint.index);

    // Determine whether this collateral belongs to SSP 2-of-2 (`t3...`), Standard P2PKH (`t1...`),
    // or wallet-native P2SH multisig (`t3...`). FluxID is populated ONLY for paired SSP nodes (M5/M7).
    let ssp_match = if let Some(vault) = ssp_vault.filter(|v| v.is_paired_flux()) {
        vault
            .derive_flux_all_addresses(network)?
            .into_iter()
            .find(|addr| addr.script_pubkey.as_slice() == utxo_script_pubkey)
    } else {
        None
    };

    let (ownership, redeem_script, flux_id, ssp_addr_index) = if let Some(ssp_addr) = ssp_match {
        let vault = ssp_vault.expect("checked above");
        let fid = vault.external_flux_id().ok();
        (
            FluxnodeOwnershipKind::SspMultisig {
                type_index: ssp_addr.type_index,
                address_index: ssp_addr.address_index,
            },
            Some(ssp_addr.redeem_script),
            fid,
            Some(ssp_addr.address_index),
        )
    } else {
        match classify_script_pubkey(utxo_script_pubkey) {
            ScriptType::P2Pkh if wallet.can_spend_script_pubkey(utxo_script_pubkey) => {
                (FluxnodeOwnershipKind::StandardP2pkh, None, None, None)
            }
            ScriptType::P2Sh if wallet.has_multisig_fluxnode_signer(utxo_script_pubkey) => {
                let rs = wallet.redeem_script_for_p2sh_script_pubkey(utxo_script_pubkey);
                (FluxnodeOwnershipKind::StandardP2sh, rs, None, None)
            }
            _ => {
                return Err(
                    "wallet does not control the private key for this collateral UTXO (watch-only or external)"
                        .to_string(),
                );
            }
        }
    };

    // Resolve operator FluxNode identity key (`fluxnodeprivkey`):
    // 1. Explicit custom WIF saved in `fluxnodes.json` (sealed when encrypted).
    // 2. SSP 2-of-2 deterministic node identity key `m/48'/19167'/0'/0'/12/{address_index}`.
    // 3. Standard unified HD seed deterministic node identity key (pinned to saved HD seed
    //    fingerprint so `encryptwallet` rotation never silently changes a deployed VPS key).
    let (node_privkey_wif, node_pubkey_hex, key_source) = if let Some(custom_wif) = saved
        .and_then(|s| s.custom_node_wif.as_deref())
        .filter(|w| !w.is_empty())
    {
        let (mut raw_sk, compressed) = wif_to_secret_key(custom_wif, network)
            .map_err(|_| "saved custom FluxNode WIF is invalid for active network".to_string())?;
        let mut sk = SecretKey::from_slice(&raw_sk)
            .map_err(|_| "saved custom FluxNode WIF scalar is invalid".to_string())?;
        raw_sk.zeroize();
        let pk = PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &sk);
        sk.non_secure_erase();
        let pk_bytes = if compressed {
            pk.serialize().to_vec()
        } else {
            pk.serialize_uncompressed().to_vec()
        };
        (
            Zeroizing::new(custom_wif.to_string()),
            hex_encode(&pk_bytes),
            "custom",
        )
    } else if let Some(addr_idx) = ssp_addr_index {
        // An unassigned collateral, or one saved before ownership was
        // known, must not implicitly opt into the compatibility scheme.
        if !saved.is_some_and(|node| node.is_ssp) {
            return Err(operator_key::CHOOSE.into());
        }
        let vault = ssp_vault.expect("ssp vault present");
        let (mut sk, pk) = vault.fluxnode_identity_key(addr_idx)?;
        let mut sk_bytes = sk.secret_bytes();
        sk.non_secure_erase();
        let wif = Zeroizing::new(secret_key_to_wif(&sk_bytes, network, true));
        sk_bytes.zeroize();
        (wif, hex_encode(&pk), "ssp-bip48")
    } else {
        let expected_fp = saved.and_then(|s| s.hd_seed_fingerprint.as_deref());
        match wallet
            .derive_hd_fluxnode_identity_key_for_fingerprint(
                expected_fp,
                &outpoint.hash,
                outpoint.index,
            )
            .map_err(|e| e.to_string())?
        {
            HdFluxnodeKeyLookup::Found { key, retired } => {
                let mut sk = SecretKey::from_slice(&*key)
                    .map_err(|_| "derived HD FluxNode key invalid".to_string())?;
                let pk = PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &sk)
                    .serialize();
                sk.non_secure_erase();
                let wif = Zeroizing::new(secret_key_to_wif(&key, network, true));
                let source = if retired {
                    "hd-seed-retired"
                } else {
                    "hd-seed"
                };
                (wif, hex_encode(&pk), source)
            }
            HdFluxnodeKeyLookup::FingerprintMismatch { expected } => {
                return Err(format!(
                    "FluxNode was configured under HD seed '{expected}' which is not present in this wallet; restore that seed or set a custom FluxNode key in Setup"
                ));
            }
            HdFluxnodeKeyLookup::NoHdSeed => {
                return Err(
                    "this legacy wallet has no HD seed; set a custom FluxNode identity key in Setup or upgrade to a 24-word HD seed"
                        .to_string(),
                );
            }
        }
    };

    Ok((
        node_privkey_wif,
        node_pubkey_hex,
        key_source,
        flux_id,
        redeem_script,
        ownership,
    ))
}

/// Resolves the collateral signing `SecretKey` ONLY when building a FluxNode `START` transaction.
/// Callers MUST call `non_secure_erase()` on the returned `SecretKey` after signing.
fn resolve_collateral_signer_unlocked(
    utxo_script_pubkey: &[u8],
    ownership: &FluxnodeOwnershipKind,
    ssp_vault: Option<&SspVaultState>,
    wallet: &Wallet,
) -> Result<SecretKey, String> {
    match ownership {
        FluxnodeOwnershipKind::SspMultisig {
            type_index,
            address_index,
        } => {
            let vault = ssp_vault.ok_or_else(|| "SSP vault is not available".to_string())?;
            let (sk, _pk) = vault.flux_signing_key(*type_index, *address_index)?;
            Ok(sk)
        }
        FluxnodeOwnershipKind::StandardP2pkh => wallet
            .signing_key_for_script_pubkey(utxo_script_pubkey)
            .map_err(|e| e.to_string())?
            .map(|(sk, _pk)| sk)
            .ok_or_else(|| {
                "wallet does not control the private key for this collateral UTXO".to_string()
            }),
        FluxnodeOwnershipKind::StandardP2sh => wallet
            .signing_key_and_redeem_script_for_p2sh_multisig(utxo_script_pubkey)
            .map_err(|e| e.to_string())?
            .map(|(sk, _pk, _rs)| sk)
            .ok_or_else(|| {
                "wallet does not hold a signing key for this P2SH multisig collateral".to_string()
            }),
        FluxnodeOwnershipKind::StandardWatchOnly | FluxnodeOwnershipKind::Unknown => Err(
            "wallet does not control the private key for this collateral UTXO (watch-only or external)"
                .to_string(),
        ),
    }
}

/// Inspects non-secret VPS setup metadata for a managed collateral WITHOUT unlocking the wallet
/// or deriving any private keys or redeem scripts (`getmanagedfluxnodesetupinfo` default `reveal=false`).
pub fn inspect_managed_fluxnode_setup_metadata<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    chain_params: &ChainParams,
    data_dir: &Path,
    target: &str,
) -> Result<ManagedFluxnodeSetupMetadata, String> {
    let snapshot = discover_managed_fluxnodes(chainstate, mempool, wallet, chain_params, data_dir)?;
    let node = find_discovered_node(&snapshot, target)
        .ok_or_else(|| format!("managed FluxNode '{target}' not found"))?
        .clone();

    let flux_id = if matches!(node.ownership, FluxnodeOwnershipKind::SspMultisig { .. }) {
        let _ssp_lock = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| "ssp vault lock poisoned".to_string())?;
        SspVaultState::load(data_dir)
            .ok()
            .flatten()
            .filter(|v| v.is_paired_flux())
            .and_then(|v| v.external_flux_id().ok())
    } else {
        None
    };

    let key_source = key_source(
        node.has_custom_node_key,
        matches!(node.ownership, FluxnodeOwnershipKind::SspMultisig { .. }),
        node.deterministic_key_supported,
    );

    Ok(ManagedFluxnodeSetupMetadata {
        txid: node.txid,
        vout: node.vout,
        name: node.name,
        tier: node.tier,
        address: node.address,
        has_redeem_script: node.ownership.requires_p2sh_nodes(),
        ownership: node.ownership,
        flux_id,
        has_custom_node_key: node.has_custom_node_key,
        key_source,
        revealed: false,
    })
}

/// Explicitly exports sensitive VPS setup fields (`txid`, `vout`, `fluxnodekey` WIF, optional SSP
/// `FluxID`, optional P2SH `redeemScript`) for a managed collateral. Requires unlocked wallet when
/// encrypted, and never derives the collateral spending key.
pub fn export_managed_fluxnode_setup_info<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    mempool: &Mutex<Mempool>,
    wallet: &Mutex<Wallet>,
    chain_params: &ChainParams,
    data_dir: &Path,
    target: &str,
) -> Result<ManagedFluxnodeSetupInfo, String> {
    let snapshot = discover_managed_fluxnodes(chainstate, mempool, wallet, chain_params, data_dir)?;
    let node = find_discovered_node(&snapshot, target)
        .ok_or_else(|| format!("managed FluxNode '{target}' not found"))?
        .clone();
    let (hash, _) = parse_strict_txid_hex(&node.txid)?;
    let outpoint = OutPoint {
        hash,
        index: node.vout,
    };
    let utxo = chainstate
        .utxo_entry(&outpoint)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "collateral UTXO not found in active chainstate".to_string())?;

    let _ssp_lock = crate::ssp::ssp_vault_lock()
        .lock()
        .map_err(|_| "ssp vault lock poisoned".to_string())?;
    let wallet_guard = wallet
        .lock()
        .map_err(|_| "wallet lock poisoned".to_string())?;
    if wallet_guard.is_encrypted() {
        wallet_guard
            .require_unlocked_ref()
            .map_err(|e| e.to_string())?;
    }
    let store = FluxnodeManagerStore::load_unsealed_with_wallet(data_dir, &wallet_guard)?;
    let ssp_vault = SspVaultState::load_unsealed_with_wallet(data_dir, &wallet_guard)?;

    let (node_privkey_wif, node_pubkey_hex, key_source, flux_id, redeem_script, ownership) =
        resolve_node_identity_unlocked(
            &outpoint,
            &utxo.script_pubkey,
            &store,
            ssp_vault.as_ref(),
            &wallet_guard,
            chain_params.network,
        )?;

    Ok(ManagedFluxnodeSetupInfo {
        txid: node.txid,
        vout: node.vout,
        name: node.name,
        tier: node.tier,
        address: node.address,
        ownership,
        flux_id,
        node_privkey_wif,
        node_pubkey_hex,
        key_source,
        redeem_script_hex: redeem_script.map(|rs| Zeroizing::new(hex_encode(&rs))),
    })
}

/// Resolve saved defaults (`None`) or an explicit list of names or public keys.
/// Only direct single-node RPC calls may supply keys outside the verified store.
pub fn resolve_delegate_pubkeys(
    saved: &[NamedDelegate],
    selection: Option<&[String]>,
    allow_raw_pubkey_hex: bool,
) -> Result<(Vec<Vec<u8>>, Vec<String>), String> {
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();

    match selection {
        None => {
            for d in saved.iter().take(MAX_NAMED_DELEGATES) {
                let raw = hex_decode(&d.pubkey_hex)?;
                if raw.len() == 33
                    && PublicKey::from_slice(&raw).is_ok()
                    && seen.insert(raw.clone())
                {
                    keys.push(raw);
                    labels.push(d.name.clone());
                }
            }
        }
        Some(items) => {
            if items.len() > MAX_NAMED_DELEGATES {
                return Err(format!(
                    "maximum of {MAX_NAMED_DELEGATES} delegates allowed per START transaction"
                ));
            }
            for raw_item in items {
                let item = raw_item.trim();
                if item.is_empty() {
                    return Err("invalid blank delegate name or public key".to_string());
                }
                if let Some(found) = saved.iter().find(|d| {
                    d.name.eq_ignore_ascii_case(item) || d.pubkey_hex.eq_ignore_ascii_case(item)
                }) {
                    let raw = hex_decode(&found.pubkey_hex)?;
                    if seen.insert(raw.clone()) {
                        keys.push(raw);
                        labels.push(found.name.clone());
                    }
                } else if allow_raw_pubkey_hex {
                    let raw = hex_decode(item).map_err(|_| {
                        format!(
                            "unknown delegate '{item}' (not in saved delegates and not a valid 66-hex compressed pubkey)"
                        )
                    })?;
                    if raw.len() != 33 || PublicKey::from_slice(&raw).is_err() {
                        return Err(format!(
                            "delegate '{item}' is not a valid 33-byte compressed secp256k1 pubkey"
                        ));
                    }
                    if seen.insert(raw.clone()) {
                        keys.push(raw);
                        labels.push(item.to_ascii_lowercase());
                    }
                } else {
                    return Err(format!(
                        "unknown delegate '{item}' (not present in MAC-verified saved delegates)"
                    ));
                }
            }
        }
    }

    Ok((keys, labels))
}

/// Omitting the managed RPC argument selects saved defaults. A TUI user who
/// unchecked those same defaults wants to keep the current on-chain list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StartDelegates<'a> {
    Saved,
    Keep,
    Replace(&'a [String]),
    Clear,
}

impl<'a> StartDelegates<'a> {
    fn from_selection(selection: Option<&'a [String]>) -> Self {
        match selection {
            None => Self::Saved,
            Some([]) => Self::Clear,
            Some(items) => Self::Replace(items),
        }
    }

    fn resolve_update(
        self,
        saved: &[NamedDelegate],
        active: bool,
        allow_raw_pubkey_hex: bool,
    ) -> Result<(Option<Vec<Vec<u8>>>, Vec<String>), String> {
        let selection = match self {
            Self::Keep => return Ok((None, Vec::new())),
            Self::Clear => return Ok((active.then(Vec::new), Vec::new())),
            Self::Saved => None,
            Self::Replace([]) => return Err("invalid empty delegate replacement".to_string()),
            Self::Replace(items) => Some(items),
        };
        let (keys, labels) = resolve_delegate_pubkeys(saved, selection, allow_raw_pubkey_hex)?;
        if !active || keys.is_empty() {
            return Ok((None, Vec::new()));
        }
        Ok((Some(keys), labels))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_discovered_fluxnode_with_snapshot<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    wallet: &Mutex<Wallet>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    mempool_metrics: &MempoolMetrics,
    fee_estimator: &Mutex<FeeEstimator>,
    mempool_flags: &ValidationFlags,
    chain_params: &ChainParams,
    tx_announce: &broadcast::Sender<Hash256>,
    data_dir: &Path,
    node: &DiscoveredFluxnode,
    delegates_active: bool,
    delegate_selection: StartDelegates<'_>,
    allow_raw_pubkey_hex: bool,
) -> Result<ManagedStartOutcome, String> {
    let display_name = node.name.clone().unwrap_or_else(|| node.outpoint_str());

    if let Some(reason) = node.start_blocked_reason.as_ref() {
        return Ok(ManagedStartOutcome {
            txid: node.txid.clone(),
            vout: node.vout,
            name: display_name,
            tier: node.tier,
            started: false,
            start_txid: None,
            delegates_used: Vec::new(),
            error: Some(reason.clone()),
        });
    }

    let (hash, _) = parse_strict_txid_hex(&node.txid)?;
    let outpoint = OutPoint {
        hash,
        index: node.vout,
    };
    let utxo = chainstate
        .utxo_entry(&outpoint)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "collateral output not found in active UTXO set".to_string())?;

    // Acquire locks in strict global order (`ssp_vault_lock -> wallet`), build the signed tx,
    // and drop BOTH locks before submitting to mempool.
    let (raw_hex, delegates_used) = {
        let _ssp_lock = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| "ssp vault lock poisoned".to_string())?;
        let wallet_guard = wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        if wallet_guard.is_encrypted() {
            wallet_guard
                .require_unlocked_ref()
                .map_err(|e| e.to_string())?;
        }
        let store = FluxnodeManagerStore::load_unsealed_with_wallet(data_dir, &wallet_guard)?;
        let ssp_vault = SspVaultState::load_unsealed_with_wallet(data_dir, &wallet_guard)?;

        let (delegates_update, delegate_labels) = delegate_selection.resolve_update(
            &store.delegates,
            delegates_active,
            allow_raw_pubkey_hex,
        )?;

        let (node_privkey_wif, _node_pubkey_hex, _key_source, _flux_id, redeem_script, ownership) =
            resolve_node_identity_unlocked(
                &outpoint,
                &utxo.script_pubkey,
                &store,
                ssp_vault.as_ref(),
                &wallet_guard,
                chain_params.network,
            )?;
        let mut collateral_secret = resolve_collateral_signer_unlocked(
            &utxo.script_pubkey,
            &ownership,
            ssp_vault.as_ref(),
            &wallet_guard,
        )?;

        let conf_entry = FluxnodeConfEntry {
            alias: display_name.clone(),
            address: node.ip.clone(),
            privkey: (*node_privkey_wif).clone(),
            collateral: outpoint.clone(),
            collateral_privkey: None,
            redeem_script: None,
        };

        let tx_res = build_fluxnode_start_tx(
            chainstate,
            &conf_entry,
            chain_params,
            &collateral_secret,
            redeem_script,
            delegates_update,
        );
        collateral_secret.non_secure_erase();
        let tx = tx_res.map_err(|e| e.message().to_string())?;

        let raw = tx
            .consensus_encode()
            .map_err(|e| format!("failed to encode FluxNode START transaction: {e:?}"))?;
        (hex_encode(&raw), delegate_labels)
    };

    match rpc_sendrawtransaction(
        chainstate,
        mempool,
        mempool_policy,
        mempool_metrics,
        fee_estimator,
        mempool_flags,
        vec![serde_json::Value::String(raw_hex)],
        chain_params,
        tx_announce,
    ) {
        Ok(val) => {
            let start_txid = val.as_str().map(ToString::to_string);
            // Best-effort record `last_start_ts` so UI reflects STARTING for 20 minutes.
            if let Ok(_ssp_lock) = crate::ssp::ssp_vault_lock().lock() {
                if let Ok(wallet_guard) = wallet.lock() {
                    if let Ok(mut store) =
                        FluxnodeManagerStore::load_unsealed_with_wallet(data_dir, &wallet_guard)
                    {
                        store.mark_started(&node.txid, node.vout, now_secs());
                        let _ = store.save_with_wallet(data_dir, &wallet_guard);
                    }
                }
            }
            Ok(ManagedStartOutcome {
                txid: node.txid.clone(),
                vout: node.vout,
                name: display_name,
                tier: node.tier,
                started: true,
                start_txid,
                delegates_used,
                error: None,
            })
        }
        Err(err) => Ok(ManagedStartOutcome {
            txid: node.txid.clone(),
            vout: node.vout,
            name: display_name,
            tier: node.tier,
            started: false,
            start_txid: None,
            delegates_used,
            error: Some(err.message().to_string()),
        }),
    }
}

/// Builds, signs, submits to mempool, and announces a consensus v6 FluxNode `START` transaction
/// for a single wallet-managed FluxNode (Standard P2PKH, wallet P2SH multisig, and SSP 2-of-2 P2SH).
#[allow(clippy::too_many_arguments)]
pub fn start_managed_fluxnode<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    wallet: &Mutex<Wallet>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    mempool_metrics: &MempoolMetrics,
    fee_estimator: &Mutex<FeeEstimator>,
    mempool_flags: &ValidationFlags,
    chain_params: &ChainParams,
    tx_announce: &broadcast::Sender<Hash256>,
    data_dir: &Path,
    target: &str,
    delegate_selection: Option<&[String]>,
    allow_raw_pubkey_hex: bool,
) -> Result<ManagedStartOutcome, String> {
    let snapshot = discover_managed_fluxnodes(chainstate, mempool, wallet, chain_params, data_dir)?;
    let node = find_discovered_node(&snapshot, target)
        .ok_or_else(|| format!("managed FluxNode '{target}' not found"))?;
    start_discovered_fluxnode_with_snapshot(
        chainstate,
        wallet,
        mempool,
        mempool_policy,
        mempool_metrics,
        fee_estimator,
        mempool_flags,
        chain_params,
        tx_announce,
        data_dir,
        node,
        snapshot.delegates_active(),
        StartDelegates::from_selection(delegate_selection),
        allow_raw_pubkey_hex,
    )
}

/// Starts all configured, mature, `Offline` FluxNodes owned by this wallet in one operation.
/// Reuses a single discovery snapshot (U5) and converts per-node errors into failed
/// `ManagedStartOutcome` entries so one failing node never aborts or hides earlier results (M2).
#[allow(clippy::too_many_arguments)]
pub fn start_all_managed_fluxnodes<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    wallet: &Mutex<Wallet>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    mempool_metrics: &MempoolMetrics,
    fee_estimator: &Mutex<FeeEstimator>,
    mempool_flags: &ValidationFlags,
    chain_params: &ChainParams,
    tx_announce: &broadcast::Sender<Hash256>,
    data_dir: &Path,
    delegate_selection: Option<&[String]>,
    allow_raw_pubkey_hex: bool,
) -> Result<Vec<ManagedStartOutcome>, String> {
    let snapshot = discover_managed_fluxnodes(chainstate, mempool, wallet, chain_params, data_dir)?;
    Ok(start_all_discovered_fluxnodes(
        chainstate,
        wallet,
        mempool,
        mempool_policy,
        mempool_metrics,
        fee_estimator,
        mempool_flags,
        chain_params,
        tx_announce,
        data_dir,
        &snapshot,
        StartDelegates::from_selection(delegate_selection),
        allow_raw_pubkey_hex,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn start_all_discovered_fluxnodes<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    wallet: &Mutex<Wallet>,
    mempool: &Mutex<Mempool>,
    mempool_policy: &MempoolPolicy,
    mempool_metrics: &MempoolMetrics,
    fee_estimator: &Mutex<FeeEstimator>,
    mempool_flags: &ValidationFlags,
    chain_params: &ChainParams,
    tx_announce: &broadcast::Sender<Hash256>,
    data_dir: &Path,
    snapshot: &ManagedFluxnodesSnapshot,
    delegate_selection: StartDelegates<'_>,
    allow_raw_pubkey_hex: bool,
) -> Vec<ManagedStartOutcome> {
    let mut outcomes = Vec::new();
    for node in snapshot.startable_nodes() {
        let outcome = match start_discovered_fluxnode_with_snapshot(
            chainstate,
            wallet,
            mempool,
            mempool_policy,
            mempool_metrics,
            fee_estimator,
            mempool_flags,
            chain_params,
            tx_announce,
            data_dir,
            node,
            snapshot.delegates_active(),
            delegate_selection,
            allow_raw_pubkey_hex,
        ) {
            Ok(o) => o,
            Err(err) => ManagedStartOutcome {
                txid: node.txid.clone(),
                vout: node.vout,
                name: node.name.clone().unwrap_or_else(|| node.outpoint_str()),
                tier: node.tier,
                started: false,
                start_txid: None,
                delegates_used: Vec::new(),
                error: Some(err),
            },
        };
        outcomes.push(outcome);
    }
    outcomes
}

/// Checks if a wallet's `data_dir` currently holds a live `FluxnodeRecord` for `outpoint`.
#[allow(dead_code)]
pub fn active_fluxnode_summary<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    outpoint: &OutPoint,
) -> Result<Option<crate::coin_control::ActiveFluxNodeInfo>, String> {
    lookup_active_fluxnode(chainstate, outpoint).map_err(|e| e.to_string())
}

#[cfg(test)]
pub(crate) mod start_fixture;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet::Wallet;

    fn sample_compressed_pubkey(byte: u8) -> String {
        let sk = SecretKey::from_slice(&[byte; 32]).unwrap();
        let pk = PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &sk);
        hex_encode(&pk.serialize())
    }

    fn sample_non_palindromic_txid(seed: u8) -> String {
        let bytes: Vec<u8> = (0..32u8).map(|i| seed.wrapping_add(i)).collect();
        hex_encode(&bytes)
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-fnmgr-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn start_delegates_only_clear_for_an_explicit_empty_selection() {
        let key = sample_compressed_pubkey(0x61);
        let saved = [validate_named_delegate("OpsBot", &key).unwrap()];
        let defaults = StartDelegates::from_selection(None);
        let clear = StartDelegates::from_selection(Some(&[]));
        assert_eq!(defaults.resolve_update(&[], true, false).unwrap().0, None);
        assert_eq!(
            defaults.resolve_update(&saved, true, false).unwrap(),
            (Some(vec![hex_decode(&key).unwrap()]), vec!["OpsBot".into()])
        );
        assert_eq!(
            StartDelegates::Keep
                .resolve_update(&saved, true, false)
                .unwrap(),
            (None, vec![])
        );
        assert_eq!(
            clear.resolve_update(&saved, true, false).unwrap(),
            (Some(vec![]), vec![])
        );
        for choice in [defaults, clear, StartDelegates::Keep] {
            assert_eq!(
                choice.resolve_update(&saved, false, false).unwrap(),
                (None, vec![])
            );
        }
        assert!(StartDelegates::Replace(&[])
            .resolve_update(&saved, true, false)
            .is_err());
        assert!(StartDelegates::Replace(&[" ".into()])
            .resolve_update(&saved, true, false)
            .is_err());
    }

    #[test]
    fn ssp_separate_operator_key_is_sealed_and_preserved_across_edits() {
        let dir = temp_test_dir("ssp-operator");
        let mut wallet = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        wallet.encryptwallet("test-passphrase-1234").unwrap();
        wallet.walletpassphrase("test-passphrase-1234", 60).unwrap();
        let txid = sample_non_palindromic_txid(0x20);
        let mut store = FluxnodeManagerStore::default();
        for change in [NodeKeyUpdate::Keep, NodeKeyUpdate::Clear] {
            assert!(store
                .configure_node(&txid, 1, "SSP", None, change, Network::Regtest, true, None)
                .is_err());
            assert!(store.nodes.is_empty());
        }
        let saved = store
            .configure_node(
                &txid,
                1,
                "SSP",
                None,
                NodeKeyUpdate::Generate,
                Network::Regtest,
                true,
                None,
            )
            .unwrap();
        let key = saved.custom_node_wif.as_deref().unwrap();
        assert!(!key.is_empty());
        store.save_with_wallet(&dir, &wallet).unwrap();
        let disk = FluxnodeManagerStore::load(&dir).unwrap().unwrap();
        assert!(disk.is_sealed());
        assert!(disk.nodes[0]
            .custom_node_wif
            .as_deref()
            .unwrap()
            .starts_with("enc:v1:"));
        let mut reloaded = FluxnodeManagerStore::load_unsealed_with_wallet(&dir, &wallet).unwrap();
        assert!(reloaded
            .configure_node(
                &txid,
                1,
                "Bad edit",
                None,
                NodeKeyUpdate::Import(Zeroizing::new("   ".into())),
                Network::Regtest,
                true,
                None,
            )
            .is_err());
        assert_eq!(reloaded.nodes[0].name, "SSP");
        assert!(reloaded.nodes[0].custom_node_wif.as_deref() == Some(key));
        let edited = reloaded
            .upsert_node(
                &txid,
                1,
                "Updated",
                None,
                None,
                Network::Regtest,
                true,
                None,
            )
            .unwrap();
        assert!(edited.custom_node_wif.as_deref() == Some(key));
        assert!(reloaded
            .configure_node(
                &txid,
                1,
                "Retry",
                None,
                NodeKeyUpdate::Generate,
                Network::Regtest,
                true,
                None
            )
            .is_err());
        assert!(reloaded.nodes[0].custom_node_wif.as_deref() == Some(key));
        assert_eq!(reloaded.nodes[0].name, "Updated");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn store_validates_names_delegates_and_encrypted_sealing_roundtrip() {
        let dir = temp_test_dir("sealing");
        let mut wallet = Wallet::load_or_create(&dir, Network::Regtest).unwrap();

        let txid = sample_non_palindromic_txid(0x10);
        let txid2 = sample_non_palindromic_txid(0x40);
        let custom_wif = secret_key_to_wif(&[0x42; 32], Network::Regtest, true);
        let pk1 = sample_compressed_pubkey(0x11);
        let pk2 = sample_compressed_pubkey(0x22);

        let mut store = FluxnodeManagerStore::default();
        store
            .upsert_node(
                &txid,
                0,
                "Cumulus-1",
                Some("1.2.3.4"),
                Some(Some(Zeroizing::new(custom_wif.clone()))),
                Network::Regtest,
                false,
                wallet.hd_fingerprint_hex(),
            )
            .expect("upsert node");
        // Updating with ip=None preserves existing IP (L11).
        let preserved = store
            .upsert_node(
                &txid,
                0,
                "Cumulus-1",
                None,
                None,
                Network::Regtest,
                false,
                wallet.hd_fingerprint_hex(),
            )
            .expect("preserve ip");
        assert_eq!(preserved.ip, "1.2.3.4");
        // Short/padded txid and short outpoint targets must be rejected (L11).
        assert!(store
            .upsert_node("a", 0, "ShortTx", None, None, Network::Regtest, false, None)
            .is_err());
        assert!(parse_outpoint_target("a:1").is_none());
        // Duplicate name for different outpoint must be rejected.
        assert!(store
            .upsert_node(
                &txid2,
                1,
                "cumulus-1",
                Some(""),
                None,
                Network::Regtest,
                false,
                None
            )
            .is_err());
        // Delegates capped at 4 and validated.
        store.add_delegate("VPS-Primary", &pk1).expect("add del 1");
        store.add_delegate("VPS-Backup", &pk2).expect("add del 2");
        assert!(store
            .add_delegate("VPS-Primary", &sample_compressed_pubkey(0x33))
            .is_err());
        assert!(store.add_delegate("BadKey", "deadbeef").is_err());
        store
            .add_delegate("Del3", &sample_compressed_pubkey(0x33))
            .unwrap();
        store
            .add_delegate("Del4", &sample_compressed_pubkey(0x44))
            .unwrap();
        assert!(store
            .add_delegate("Del5", &sample_compressed_pubkey(0x55))
            .is_err());

        // Strict delegate resolution (L8) rejects raw hex not in MAC-verified saved delegates.
        let unverified_pk = sample_compressed_pubkey(0x66);
        assert!(resolve_delegate_pubkeys(
            &store.delegates,
            Some(std::slice::from_ref(&unverified_pk)),
            false
        )
        .is_err());
        assert!(resolve_delegate_pubkeys(&store.delegates, Some(&[unverified_pk]), true).is_ok());

        // Save unencrypted, then encrypt wallet -> fluxnodes.json must be sealed & MAC-protected.
        store.save_with_wallet(&dir, &wallet).unwrap();
        wallet
            .encryptwallet("test-passphrase-1234")
            .expect("encrypt wallet");

        let on_disk = FluxnodeManagerStore::load(&dir).unwrap().unwrap();
        assert!(
            on_disk.is_sealed(),
            "custom WIF must be sealed after encryptwallet"
        );
        assert!(!on_disk.has_unsealed_secrets());
        assert!(on_disk.integrity_mac_hex.is_some());
        assert!(on_disk.nodes[0]
            .custom_node_wif
            .as_deref()
            .unwrap()
            .starts_with("enc:v1:"));

        // Locked wallet can still read non-secret metadata safely without leaking ciphertext.
        let ro = FluxnodeManagerStore::load_metadata_readonly(&dir).unwrap();
        assert_eq!(ro.nodes[0].name, "Cumulus-1");
        assert_eq!(ro.nodes[0].custom_node_wif.as_deref(), Some("<redacted>"));
        assert_eq!(ro.delegates.len(), 4);

        // Unlocking wallet restores exact unsealed custom WIF and passes MAC verification.
        wallet
            .walletpassphrase("test-passphrase-1234", 60)
            .expect("unlock");
        let unsealed =
            FluxnodeManagerStore::load_unsealed_with_wallet(&dir, &wallet).expect("unseal");
        assert_eq!(
            unsealed.nodes[0].custom_node_wif.as_deref(),
            Some(custom_wif.as_str())
        );

        // Tampering with delegate pubkey on disk must fail integrity MAC check.
        let mut tampered = FluxnodeManagerStore::load(&dir).unwrap().unwrap();
        tampered.delegates[0].name = "Attacker".to_string();
        tampered.save(&dir).unwrap();
        assert!(
            FluxnodeManagerStore::load_unsealed_with_wallet(&dir, &wallet).is_err(),
            "tampered fluxnodes.json must fail MAC check"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fluxnode_store_reencrypts_atomically_on_wallet_dek_rotation() {
        let dir = temp_test_dir("rekey");
        let mut wallet = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        let txid = sample_non_palindromic_txid(0x33);
        let custom_wif = secret_key_to_wif(&[0x77; 32], Network::Regtest, true);
        let mut store = FluxnodeManagerStore::default();
        store
            .upsert_node(
                &txid,
                0,
                "Nimbus-Main",
                Some("10.0.0.5"),
                Some(Some(Zeroizing::new(custom_wif.clone()))),
                Network::Regtest,
                false,
                wallet.hd_fingerprint_hex(),
            )
            .unwrap();
        store
            .add_delegate("Ops-1", &sample_compressed_pubkey(0x51))
            .unwrap();
        store.save_with_wallet(&dir, &wallet).unwrap();

        wallet.encryptwallet("old-pass-12345").unwrap();
        let sealed_before = FluxnodeManagerStore::load(&dir).unwrap().unwrap().nodes[0]
            .custom_node_wif
            .clone();

        // Rekey DEK atomically alongside wallet.dat.
        wallet
            .walletpassphrasechange_with_rekey("old-pass-12345", "new-pass-67890", true)
            .expect("rekey wallet + sidecars");
        let sealed_after = FluxnodeManagerStore::load(&dir).unwrap().unwrap().nodes[0]
            .custom_node_wif
            .clone();
        assert_ne!(
            sealed_before, sealed_after,
            "DEK rotation must re-seal custom WIF"
        );

        wallet.walletpassphrase("new-pass-67890", 60).unwrap();
        let unsealed = FluxnodeManagerStore::load_unsealed_with_wallet(&dir, &wallet)
            .expect("unseal after rekey");
        assert_eq!(
            unsealed.nodes[0].custom_node_wif.as_deref(),
            Some(custom_wif.as_str())
        );
        assert_eq!(unsealed.delegates[0].name, "Ops-1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encryptwallet_seed_rotation_preserves_standard_node_identity_key_h1() {
        let dir = temp_test_dir("h1-seed-rotate");
        let mut wallet = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        let addr = wallet.generate_new_address(true).unwrap();
        let script =
            fluxd_primitives::address::address_to_script_pubkey(&addr, Network::Regtest).unwrap();
        let txid = sample_non_palindromic_txid(0x80);
        let (hash, _) = parse_strict_txid_hex(&txid).unwrap();
        let outpoint = OutPoint { hash, index: 1 };

        // Save a Standard node BEFORE encrypting (when seed_backed_up == false, so encryptwallet
        // will rotate the active HD seed to a fresh one and retire the pre-encryption seed).
        let old_fp = wallet.hd_fingerprint_hex().expect("hd fp before encrypt");
        let mut store = FluxnodeManagerStore::default();
        store
            .upsert_node(
                &txid,
                1,
                "Deployed-Cumulus",
                Some("5.6.7.8"),
                None,
                Network::Regtest,
                false,
                Some(old_fp.clone()),
            )
            .unwrap();
        store.save_with_wallet(&dir, &wallet).unwrap();

        let (wif_before, pk_before, src_before, fid_before, _, _) = resolve_node_identity_unlocked(
            &outpoint,
            &script,
            &store,
            None,
            &wallet,
            Network::Regtest,
        )
        .expect("identity before encrypt");
        assert_eq!(src_before, "hd-seed");
        assert!(
            fid_before.is_none(),
            "Standard nodes must not expose an unsignable FluxID"
        );

        // Encrypt wallet -> rotates active HD seed!
        wallet.encryptwallet("passphrase-h1-test").unwrap();
        let new_fp = wallet.hd_fingerprint_hex().expect("hd fp after encrypt");
        assert_ne!(old_fp, new_fp, "encryptwallet rotates unbacked HD seed");

        wallet.walletpassphrase("passphrase-h1-test", 60).unwrap();
        let loaded = FluxnodeManagerStore::load_unsealed_with_wallet(&dir, &wallet).unwrap();
        let (wif_after, pk_after, src_after, _, _, _) = resolve_node_identity_unlocked(
            &outpoint,
            &script,
            &loaded,
            None,
            &wallet,
            Network::Regtest,
        )
        .expect("identity after encrypt");
        assert_eq!(
            *wif_before, *wif_after,
            "H1: encryptwallet seed rotation MUST NOT silently change a deployed Standard node WIF"
        );
        assert_eq!(pk_before, pk_after);
        assert_eq!(src_after, "hd-seed-retired");

        // Verify mismatch guard: an unrecognized seed fingerprint must fail closed.
        let mut mismatch_store = loaded.clone();
        mismatch_store.nodes[0].hd_seed_fingerprint = Some("deadbeef".to_string());
        let mismatch_err = resolve_node_identity_unlocked(
            &outpoint,
            &script,
            &mismatch_store,
            None,
            &wallet,
            Network::Regtest,
        )
        .unwrap_err();
        assert!(mismatch_err.contains("deadbeef"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_metadata_readonly_drops_malformed_delegates_and_sanitizes_l9() {
        let dir = temp_test_dir("l9-sanitize");
        let raw = r#"{
            "version": 1,
            "nodes": [
                {"txid": "badtx", "vout": 0, "name": "Invalid"},
                {"txid": "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20", "vout": 0, "name": "Safe\u001b[31mNode", "ip": "1.2.3.4\n"}
            ],
            "delegates": [
                {"name": "BadUTF8", "pubkey_hex": "éééééééééé"},
                {"name": "Short", "pubkey_hex": "deadbeef"}
            ]
        }"#;
        fs::write(FluxnodeManagerStore::path_for(&dir), raw).unwrap();
        let loaded = FluxnodeManagerStore::load_metadata_readonly(&dir).unwrap();
        assert_eq!(loaded.nodes.len(), 1);
        assert!(!loaded.nodes[0].name.contains('\x1b'));
        assert!(loaded.delegates.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
