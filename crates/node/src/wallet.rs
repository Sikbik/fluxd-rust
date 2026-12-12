pub(crate) mod address_export;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::{
    Algorithm as Argon2Algorithm, Argon2, Params as Argon2Params, Version as Argon2Version,
};
use bech32::primitives::decode::CheckedHrpstring;
use bech32::{Bech32, Hrp};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit};
use fluxd_chainstate::state::ChainState;
use sapling_crypto::keys::{NullifierDerivingKey, PreparedIncomingViewingKey};
use sapling_crypto::note::{ExtractedNoteCommitment, Rseed};
use sapling_crypto::note_encryption::{
    try_sapling_note_decryption, SaplingDomain, Zip212Enforcement,
};
use sapling_crypto::{
    zip32::ExtendedSpendingKey, CommitmentTree as SaplingCommitmentTree,
    IncrementalWitness as SaplingIncrementalWitness, Node as SaplingNode, PaymentAddress,
};
use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};
use zcash_note_encryption::{EphemeralKeyBytes, ShieldedOutput, ENC_CIPHERTEXT_SIZE};
use zcash_primitives::merkle_tree::{
    read_commitment_tree, read_incremental_witness, write_commitment_tree,
    write_incremental_witness,
};
use zip32::DiversifierIndex;

use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_primitives::block::Block;
use fluxd_primitives::encoding::{DecodeError, Decoder, Encoder};
use fluxd_primitives::hash::{hash160, sha256};
use fluxd_primitives::outpoint::OutPoint;
use fluxd_primitives::{script_pubkey_to_address, secret_key_to_wif, wif_to_secret_key};
use fluxd_script::message::signed_message_hash;
use fluxd_storage::KeyValueStore;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::coin_control::CoinControlStore;
use crate::hd_wallet::{
    ct_eq_32, hmac_sha256, HdMasterSeed, HdPublicMeta, DEFAULT_HD_GAP_LIMIT, MAX_HD_GAP_LIMIT,
    MAX_UNHARDENED_HD_INDEX,
};

pub const WALLET_FILE_NAME: &str = "wallet.dat";

pub const WALLET_FILE_VERSION: u32 = 17;
const WALLET_FILE_VERSION_V16: u32 = 16;
pub const MAX_HD_DISCOVERY_LIMIT: u32 = 10_000;
pub const MAX_KEYPOOL_SIZE: usize = 10_000;
/// Sentinel `unlocked_until` value representing an unlocked wallet with auto-lock disabled (`timeout = 0`).
pub const WALLET_UNLOCK_NO_TIMEOUT: u64 = i64::MAX as u64;
pub const MIN_WALLET_PASSPHRASE_LEN: usize = 8;

const WALLET_DUMP_EPOCH: &str = "1970-01-01T00:00:00Z";
const DEFAULT_KEYPOOL_SIZE: usize = 100;
const WALLET_SECRETS_VERSION_V1: u32 = 1;
const WALLET_SECRETS_VERSION: u32 = 2;
const WALLET_ENCRYPTION_VERSION_LEGACY_V1: u8 = 1;
const WALLET_ENCRYPTION_VERSION_WRAPPED_DEK_V2: u8 = 2;
const WALLET_ENCRYPTION_SALT_BYTES: usize = 16;
const WALLET_ENCRYPTION_NONCE_BYTES: usize = 12;
const WALLET_REKEY_JOURNAL_FILE_NAME: &str = "wallet.dat.rekey.journal";
pub(crate) const MAX_WALLET_KDF_MEM_KIB: u32 = 512 * 1024;
pub(crate) const MAX_WALLET_KDF_ITERS: u32 = 64;
pub(crate) const MAX_WALLET_KDF_PARALLELISM: u32 = 16;

#[derive(Clone)]
struct WalletKdfParams {
    mem_kib: u32,
    iters: u32,
    parallelism: u32,
    salt: [u8; WALLET_ENCRYPTION_SALT_BYTES],
}

#[derive(Clone)]
struct WrappedDek {
    nonce: [u8; WALLET_ENCRYPTION_NONCE_BYTES],
    ciphertext: Vec<u8>,
}

#[derive(Clone)]
struct WalletEncryptedSecrets {
    kdf: WalletKdfParams,
    wrapped_dek: Option<WrappedDek>,
    nonce: [u8; WALLET_ENCRYPTION_NONCE_BYTES],
    ciphertext: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RekeyJournalEntry {
    staged_name: String,
    target_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RekeyJournal {
    version: u32,
    entries: Vec<RekeyJournalEntry>,
}

#[derive(Clone)]
struct KeyPoolEntry {
    key: WalletKey,
    created_at: u64,
}

#[derive(Clone)]
struct SaplingKeyEntry {
    extfvk: [u8; 169],
    extsk: Option<[u8; 169]>,
    next_diversifier_index: [u8; 11],
}

impl Drop for SaplingKeyEntry {
    fn drop(&mut self) {
        if let Some(extsk) = self.extsk.as_mut() {
            extsk.zeroize();
        }
    }
}

#[derive(Clone)]
struct SaplingViewingKeyEntry {
    extfvk: [u8; 169],
    next_diversifier_index: [u8; 11],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SaplingRseedBytes {
    BeforeZip212([u8; 32]),
    AfterZip212([u8; 32]),
}

impl SaplingRseedBytes {
    pub(crate) fn from_rseed(rseed: &Rseed) -> Self {
        match *rseed {
            Rseed::BeforeZip212(rcm) => SaplingRseedBytes::BeforeZip212(rcm.to_bytes()),
            Rseed::AfterZip212(bytes) => SaplingRseedBytes::AfterZip212(bytes),
        }
    }

    pub(crate) fn to_rseed(self) -> Option<Rseed> {
        match self {
            SaplingRseedBytes::BeforeZip212(bytes) => {
                Option::from(jubjub::Fr::from_bytes(&bytes)).map(Rseed::BeforeZip212)
            }
            SaplingRseedBytes::AfterZip212(bytes) => Some(Rseed::AfterZip212(bytes)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SaplingNoteRecord {
    pub(crate) address: [u8; 43],
    pub(crate) value: i64,
    pub(crate) height: i32,
    pub(crate) position: u64,
    pub(crate) nullifier: [u8; 32],
    pub(crate) rseed: Option<SaplingRseedBytes>,
}

pub(crate) type SaplingNoteKey = (Hash256, u32);

#[derive(Debug)]
pub enum WalletError {
    Io(std::io::Error),
    Decode(DecodeError),
    InvalidData(&'static str),
    ChainState(String),
    NetworkMismatch { expected: Network, found: Network },
    InvalidSecretKey,
    WalletLocked,
    WalletNotEncrypted,
    WalletAlreadyEncrypted,
    IncorrectPassphrase,
}

impl std::fmt::Display for WalletError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletError::Io(err) => write!(f, "{err}"),
            WalletError::Decode(err) => write!(f, "{err}"),
            WalletError::InvalidData(msg) => write!(f, "{msg}"),
            WalletError::ChainState(message) => write!(f, "{message}"),
            WalletError::NetworkMismatch { expected, found } => write!(
                f,
                "wallet network mismatch (expected {expected:?}, found {found:?})"
            ),
            WalletError::InvalidSecretKey => write!(f, "invalid secret key"),
            WalletError::WalletLocked => write!(f, "wallet is locked"),
            WalletError::WalletNotEncrypted => write!(f, "wallet is not encrypted"),
            WalletError::WalletAlreadyEncrypted => write!(f, "wallet is already encrypted"),
            WalletError::IncorrectPassphrase => write!(f, "incorrect wallet passphrase"),
        }
    }
}

impl std::error::Error for WalletError {}

impl From<std::io::Error> for WalletError {
    fn from(err: std::io::Error) -> Self {
        WalletError::Io(err)
    }
}

impl From<DecodeError> for WalletError {
    fn from(err: DecodeError) -> Self {
        WalletError::Decode(err)
    }
}

#[derive(Clone)]
struct WalletKey {
    key_hash: [u8; 20],
    secret: Option<[u8; 32]>,
    compressed: bool,
    pubkey_bytes: Vec<u8>,
}

impl Drop for WalletKey {
    fn drop(&mut self) {
        if let Some(secret) = self.secret.as_mut() {
            secret.zeroize();
        }
    }
}

impl WalletKey {
    fn from_secret(secret: [u8; 32], compressed: bool) -> Result<Self, WalletError> {
        let secret_key =
            SecretKey::from_slice(&secret).map_err(|_| WalletError::InvalidSecretKey)?;
        let pubkey = PublicKey::from_secret_key(secp(), &secret_key);
        let pubkey_bytes = if compressed {
            pubkey.serialize().to_vec()
        } else {
            pubkey.serialize_uncompressed().to_vec()
        };
        Ok(Self {
            key_hash: hash160(&pubkey_bytes),
            secret: Some(secret),
            compressed,
            pubkey_bytes,
        })
    }

    fn secret_key(&self) -> Result<SecretKey, WalletError> {
        let secret = self.secret.ok_or(WalletError::WalletLocked)?;
        SecretKey::from_slice(&secret).map_err(|_| WalletError::InvalidSecretKey)
    }

    fn pubkey(&self) -> Result<PublicKey, WalletError> {
        let secret = self.secret_key()?;
        Ok(PublicKey::from_secret_key(secp(), &secret))
    }

    fn ensure_pubkey_bytes(&mut self) -> Result<(), WalletError> {
        if !self.pubkey_bytes.is_empty() {
            return Ok(());
        }
        if self.secret.is_none() {
            return Ok(());
        }
        let pubkey = self.pubkey()?;
        self.pubkey_bytes = if self.compressed {
            pubkey.serialize().to_vec()
        } else {
            pubkey.serialize_uncompressed().to_vec()
        };
        Ok(())
    }

    fn validate_pubkey_bytes(&self) -> Result<(), WalletError> {
        if self.pubkey_bytes.is_empty() {
            return Ok(());
        }
        let expected_len = if self.compressed { 33 } else { 65 };
        if self.pubkey_bytes.len() != expected_len {
            return Err(WalletError::InvalidData("wallet pubkey length mismatch"));
        }
        PublicKey::from_slice(&self.pubkey_bytes)
            .map_err(|_| WalletError::InvalidData("wallet contains invalid pubkey bytes"))?;
        if hash160(&self.pubkey_bytes) != self.key_hash {
            return Err(WalletError::InvalidData("wallet pubkey hash mismatch"));
        }
        Ok(())
    }

    fn pubkey_bytes(&self) -> Result<Vec<u8>, WalletError> {
        if !self.pubkey_bytes.is_empty() {
            return Ok(self.pubkey_bytes.clone());
        }
        let pubkey = self.pubkey()?;
        Ok(if self.compressed {
            pubkey.serialize().to_vec()
        } else {
            pubkey.serialize_uncompressed().to_vec()
        })
    }

    fn p2pkh_key_hash(&self) -> Result<[u8; 20], WalletError> {
        Ok(self.key_hash)
    }

    fn p2pkh_script_pubkey(&self) -> Result<Vec<u8>, WalletError> {
        Ok(p2pkh_script(&self.key_hash))
    }

    fn address(&self, network: Network) -> Result<String, WalletError> {
        let script_pubkey = self.p2pkh_script_pubkey()?;
        script_pubkey_to_address(&script_pubkey, network)
            .ok_or(WalletError::InvalidData("failed to encode address"))
    }

    fn wif(&self, network: Network) -> Result<String, WalletError> {
        let secret = self.secret.as_ref().ok_or(WalletError::WalletLocked)?;
        Ok(secret_key_to_wif(secret, network, self.compressed))
    }
}

pub struct Wallet {
    path: PathBuf,
    network: Network,
    keys: Vec<WalletKey>,
    watch_scripts: Vec<Vec<u8>>,
    redeem_scripts: BTreeMap<[u8; 20], Vec<u8>>,
    address_labels: BTreeMap<Vec<u8>, String>,
    tx_history: BTreeSet<Hash256>,
    tx_received_at: BTreeMap<Hash256, u64>,
    tx_store: BTreeMap<Hash256, Vec<u8>>,
    tx_values: BTreeMap<Hash256, BTreeMap<String, String>>,
    keypool: VecDeque<KeyPoolEntry>,
    sapling_keys: Vec<SaplingKeyEntry>,
    sapling_viewing_keys: Vec<SaplingViewingKeyEntry>,
    change_key_hashes: BTreeSet<[u8; 20]>,
    sapling_scan_height: i32,
    sapling_scan_hash: Hash256,
    sapling_next_position: u64,
    sapling_notes: BTreeMap<SaplingNoteKey, SaplingNoteRecord>,
    sapling_tree: SaplingCommitmentTree,
    sapling_witnesses: BTreeMap<SaplingNoteKey, SaplingIncrementalWitness>,
    revision: u64,
    coin_control: CoinControlStore,
    pay_tx_fee_per_kb: i64,
    encrypted_secrets: Option<WalletEncryptedSecrets>,
    covered_transparent_keys: HashSet<([u8; 20], bool)>,
    covered_sapling_keys: HashSet<[u8; 169]>,
    orphaned_transparent_keys: BTreeSet<[u8; 20]>,
    orphaned_sapling_keys: BTreeSet<[u8; 169]>,
    imported_key_hashes: BTreeSet<[u8; 20]>,
    hd_meta: Option<HdPublicMeta>,
    hd_seed: Option<HdMasterSeed>,
    retired_hd_seeds: Vec<HdMasterSeed>,
    retired_hd_fingerprints: Vec<([u8; 4], bool)>,
    sidecars_sealed: bool,
    header_mac: Option<[u8; 32]>,
    integrity_alert: Option<String>,
    unlocked_key: Option<[u8; 32]>,
    unlocked_until: u64,
    unlock_generation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetiredHdSeedInfo {
    pub fingerprint: String,
    pub has_passphrase: bool,
}

/// Outcome of deriving a deterministic FluxNode identity key from the wallet's active or retired
/// unified HD seed matching an optional pinned seed fingerprint.
pub enum HdFluxnodeKeyLookup {
    Found {
        key: Zeroizing<[u8; 32]>,
        retired: bool,
    },
    NoHdSeed,
    FingerprintMismatch {
        expected: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HdRestoreSummary {
    pub fingerprint: String,
    pub birthday_height: i32,
    pub receive_keys_derived: u32,
    pub change_keys_derived: u32,
    pub sapling_restored: bool,
    pub has_passphrase: bool,
    pub backup_path: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HdLegacyUpgradeSummary {
    pub fingerprint: String,
    pub legacy_transparent_keys_preserved: usize,
    pub legacy_sapling_keys_preserved: usize,
    pub keypool_keys_derived: usize,
    pub backup_path: Option<String>,
}

impl Drop for Wallet {
    fn drop(&mut self) {
        if let Some(key) = self.unlocked_key.as_mut() {
            key.zeroize();
        }
        self.hd_seed = None;
        self.retired_hd_seeds.clear();
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TransparentAddressInfo {
    pub address: String,
    pub label: Option<String>,
    pub is_change: bool,
    pub is_imported: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SaplingAddressInfo {
    pub address: String,
    pub is_watchonly: bool,
    pub is_imported: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImportedKeyKind {
    TransparentWif { compressed: bool },
    SaplingExtsk,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PrivateKeyPreview {
    pub kind: ImportedKeyKind,
    pub address: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportedWifResult {
    pub address: String,
    pub script_pubkey: Vec<u8>,
    pub was_new: bool,
    pub is_imported_standalone: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportedSaplingResult {
    pub address: String,
    pub was_new: bool,
    pub is_imported_standalone: bool,
}

fn sapling_extsk_hrp(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "secret-extended-key-main",
        Network::Testnet => "secret-extended-key-test",
        Network::Regtest => "secret-extended-key-regtest",
    }
}

fn sapling_address_hrp(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "za",
        Network::Testnet => "ztestacadia",
        Network::Regtest => "zregtestsapling",
    }
}

fn parse_sapling_extsk_bech32(
    zkey: &str,
    network: Network,
) -> Result<Zeroizing<[u8; 169]>, &'static str> {
    let checked = CheckedHrpstring::new::<Bech32>(zkey).map_err(|_| "invalid spending key")?;
    let expected_hrp = sapling_extsk_hrp(network);
    let hrp = checked.hrp();
    let actual_hrp = hrp.as_str();
    if actual_hrp != expected_hrp {
        if matches!(
            actual_hrp,
            "secret-extended-key-main" | "secret-extended-key-test" | "secret-extended-key-regtest"
        ) {
            return Err("wrong network Sapling spending key");
        }
        return Err("invalid spending key");
    }
    let data = Zeroizing::new(checked.byte_iter().collect::<Vec<u8>>());
    if data.len() != 169 {
        return Err("invalid spending key");
    }
    let mut extsk = Zeroizing::new([0u8; 169]);
    extsk.copy_from_slice(&data);
    let _ = ExtendedSpendingKey::from_bytes(&*extsk)
        .map_err(|_| "invalid sapling spending key encoding")?;
    Ok(extsk)
}

/// Validates a transparent WIF or Sapling Bech32 spending key without mutating wallet state,
/// returning only its key kind and derived public address while zeroizing all secret bytes.
/// Never echoes any characters from `raw` in error messages.
pub fn preview_private_key_address(
    raw: &str,
    network: Network,
) -> Result<PrivateKeyPreview, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty private key");
    }
    if trimmed.starts_with("secret-extended-key-") {
        let extsk = parse_sapling_extsk_bech32(trimmed, network)?;
        let extfvk = sapling_extfvk_from_extsk(&extsk)
            .map_err(|_| "invalid sapling spending key encoding")?;
        let extfvk_parsed = sapling_crypto::zip32::ExtendedFullViewingKey::read(extfvk.as_slice())
            .map_err(|_| "invalid sapling viewing key encoding")?;
        let (_, addr) = extfvk_parsed.default_address();
        let hrp =
            Hrp::parse(sapling_address_hrp(network)).map_err(|_| "invalid sapling address hrp")?;
        let address = bech32::encode::<Bech32>(hrp, addr.to_bytes().as_slice())
            .map_err(|_| "failed to encode sapling address")?;
        return Ok(PrivateKeyPreview {
            kind: ImportedKeyKind::SaplingExtsk,
            address,
        });
    }
    match wif_to_secret_key(trimmed, network) {
        Ok((mut raw_secret, compressed)) => {
            let secret = Zeroizing::new(raw_secret);
            raw_secret.zeroize();
            let key = WalletKey::from_secret(*secret, compressed)
                .map_err(|_| "invalid secp256k1 private key")?;
            let address = key
                .address(network)
                .map_err(|_| "failed to derive transparent address")?;
            Ok(PrivateKeyPreview {
                kind: ImportedKeyKind::TransparentWif { compressed },
                address,
            })
        }
        Err(_) => {
            // Distinguish wrong-network WIFs without exposing key material.
            let other_network = match network {
                Network::Mainnet => Network::Testnet,
                Network::Testnet | Network::Regtest => Network::Mainnet,
            };
            if let Ok((mut other_secret, _)) = wif_to_secret_key(trimmed, other_network) {
                other_secret.zeroize();
                return Err("wrong network WIF private key");
            }
            Err("invalid WIF or Sapling spending key")
        }
    }
}

impl Wallet {
    pub fn data_dir(&self) -> PathBuf {
        self.path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    }

    pub fn load_or_create(data_dir: &Path, network: Network) -> Result<Self, WalletError> {
        recover_pending_rekey_journal(data_dir)?;
        let path = data_dir.join(WALLET_FILE_NAME);
        match fs::read(&path) {
            Ok(bytes) => {
                let wallet = Self::decode(&path, network, &bytes)?;
                Ok(wallet)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Refuse to silently initialize an empty wallet if an interrupted atomic-save
                // temp file is present in `data_dir` (crash recovery guard).
                let has_stray_tmp = fs::read_dir(data_dir).ok().is_some_and(|entries| {
                    entries.flatten().any(|entry| {
                        let name = entry.file_name();
                        let s = name.to_string_lossy();
                        s == "wallet.tmp"
                            || s.starts_with("wallet.dat.tmp")
                            || s.starts_with("wallet.dat.stage")
                    })
                });
                if has_stray_tmp {
                    return Err(WalletError::InvalidData(
                        "wallet.dat is missing while a temporary wallet file exists; inspect data_dir before continuing",
                    ));
                }
                let coin_control = CoinControlStore::load_or_default(data_dir)?;
                let hd_seed = HdMasterSeed::generate_new("")
                    .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
                let hd_meta = HdPublicMeta {
                    scheme_id: hd_seed.scheme_id,
                    fingerprint: hd_seed.fingerprint,
                    birthday_height: 0,
                    next_receive_index: 0,
                    next_change_index: 0,
                    has_passphrase: false,
                    seed_backed_up: false,
                };
                Ok(Self {
                    path,
                    network,
                    keys: Vec::new(),
                    watch_scripts: Vec::new(),
                    redeem_scripts: BTreeMap::new(),
                    address_labels: BTreeMap::new(),
                    tx_history: BTreeSet::new(),
                    tx_received_at: BTreeMap::new(),
                    tx_store: BTreeMap::new(),
                    tx_values: BTreeMap::new(),
                    keypool: VecDeque::new(),
                    sapling_keys: Vec::new(),
                    sapling_viewing_keys: Vec::new(),
                    change_key_hashes: BTreeSet::new(),
                    sapling_scan_height: -1,
                    sapling_scan_hash: [0u8; 32],
                    sapling_next_position: 0,
                    sapling_notes: BTreeMap::new(),
                    sapling_tree: SaplingCommitmentTree::empty(),
                    sapling_witnesses: BTreeMap::new(),
                    revision: 0,
                    coin_control,
                    pay_tx_fee_per_kb: 0,
                    encrypted_secrets: None,
                    covered_transparent_keys: HashSet::new(),
                    covered_sapling_keys: HashSet::new(),
                    orphaned_transparent_keys: BTreeSet::new(),
                    orphaned_sapling_keys: BTreeSet::new(),
                    imported_key_hashes: BTreeSet::new(),
                    hd_meta: Some(hd_meta),
                    hd_seed: Some(hd_seed),
                    retired_hd_seeds: Vec::new(),
                    retired_hd_fingerprints: Vec::new(),
                    sidecars_sealed: false,
                    header_mac: None,
                    integrity_alert: None,
                    unlocked_key: None,
                    unlocked_until: 0,
                    unlock_generation: 0,
                })
            }
            Err(err) => Err(WalletError::Io(err)),
        }
    }

    pub fn pay_tx_fee_per_kb(&self) -> i64 {
        self.pay_tx_fee_per_kb
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn label_for_script_pubkey(&self, script_pubkey: &[u8]) -> Option<&str> {
        self.address_labels
            .get(script_pubkey)
            .map(|label| label.as_str())
    }

    pub fn set_label_for_script_pubkey(
        &mut self,
        script_pubkey: Vec<u8>,
        label: String,
    ) -> Result<(), WalletError> {
        self.lock_if_expired();
        if label.is_empty() {
            let prev = self.address_labels.remove(script_pubkey.as_slice());
            if prev.is_none() {
                return Ok(());
            }
            if let Err(err) = self.save() {
                if let Some(prev) = prev {
                    self.address_labels.insert(script_pubkey, prev);
                }
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
            return Ok(());
        }

        if self
            .address_labels
            .get(script_pubkey.as_slice())
            .is_some_and(|existing| existing == &label)
        {
            return Ok(());
        }

        let prev = self.address_labels.insert(script_pubkey.clone(), label);
        if let Err(err) = self.save() {
            match prev {
                Some(prev) => {
                    self.address_labels.insert(script_pubkey, prev);
                }
                None => {
                    self.address_labels.remove(script_pubkey.as_slice());
                }
            }
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub fn is_encrypted(&self) -> bool {
        self.encrypted_secrets.is_some()
    }

    pub fn unlocked_until(&mut self) -> u64 {
        self.lock_if_expired();
        self.unlocked_until
    }

    pub(crate) fn unlock_generation(&self) -> u64 {
        self.unlock_generation
    }

    pub(crate) fn is_unlocked_in_memory(&self) -> bool {
        self.unlocked_key.is_some()
    }

    pub fn orphaned_key_count(&self) -> usize {
        self.orphaned_transparent_keys.len() + self.orphaned_sapling_keys.len()
    }

    pub fn hd_meta(&self) -> Option<&HdPublicMeta> {
        self.hd_meta.as_ref()
    }

    pub fn hd_fingerprint_hex(&self) -> Option<String> {
        self.hd_meta.as_ref().map(HdPublicMeta::fingerprint_hex)
    }

    pub fn has_hd_seed(&self) -> bool {
        self.hd_meta.is_some()
    }

    pub fn retired_hd_seeds_info(&self) -> Vec<RetiredHdSeedInfo> {
        if !self.retired_hd_seeds.is_empty() {
            self.retired_hd_seeds
                .iter()
                .map(|seed| RetiredHdSeedInfo {
                    fingerprint: format!(
                        "{:02x}{:02x}{:02x}{:02x}",
                        seed.fingerprint[0],
                        seed.fingerprint[1],
                        seed.fingerprint[2],
                        seed.fingerprint[3]
                    ),
                    has_passphrase: seed.has_passphrase,
                })
                .collect()
        } else {
            self.retired_hd_fingerprints
                .iter()
                .map(|(fp, has_passphrase)| RetiredHdSeedInfo {
                    fingerprint: format!("{:02x}{:02x}{:02x}{:02x}", fp[0], fp[1], fp[2], fp[3]),
                    has_passphrase: *has_passphrase,
                })
                .collect()
        }
    }

    pub fn retired_hd_seed_count(&self) -> usize {
        self.retired_hd_seeds
            .len()
            .max(self.retired_hd_fingerprints.len())
    }

    pub fn sidecars_sealed(&self) -> bool {
        self.sidecars_sealed
    }

    #[cfg(test)]
    pub(crate) fn set_sidecars_sealed_for_test(&mut self, sealed: bool) {
        self.sidecars_sealed = sealed;
    }

    pub fn integrity_alert(&self) -> Option<&str> {
        self.integrity_alert.as_deref()
    }

    pub fn set_integrity_alert(&mut self, alert: String) {
        self.integrity_alert = Some(alert);
    }

    pub fn imported_sapling_key_count(&self) -> usize {
        if self.hd_meta.is_some() {
            self.sapling_keys.len().saturating_sub(1)
        } else {
            0
        }
    }

    pub fn imported_key_count(&self) -> usize {
        self.imported_key_hashes.len() + self.imported_sapling_key_count()
    }

    pub fn is_imported_key_hash(&self, key_hash: &[u8; 20]) -> bool {
        self.imported_key_hashes.contains(key_hash)
    }

    /// Returns `true` when this wallet already contains keys, history, Sapling state,
    /// confirmed HD backups, retired seeds, or vault sidecars on disk (M4).
    pub fn has_populated_state(&self) -> bool {
        let data_dir = self.data_dir();
        let has_sidecars = crate::pq_vault::PqVaultStore::path_for(&data_dir).exists()
            || crate::ssp::SspVaultState::path_for(&data_dir).exists()
            || crate::pq_timelock::PqTimelockVaultStore::path_for(&data_dir).exists();
        !self.keys.is_empty()
            || !self.keypool.is_empty()
            || !self.sapling_keys.is_empty()
            || !self.sapling_viewing_keys.is_empty()
            || !self.tx_history.is_empty()
            || !self.sapling_notes.is_empty()
            || !self.retired_hd_seeds.is_empty()
            || !self.retired_hd_fingerprints.is_empty()
            || self.hd_meta.as_ref().is_some_and(|m| {
                m.next_receive_index > 0 || m.next_change_index > 0 || m.seed_backed_up
            })
            || has_sidecars
    }

    /// Exports the active BIP-39 recovery phrase inside a `Zeroizing<String>`.
    /// Encrypted wallets must be unlocked first. Unencrypted wallets refuse reveal unless
    /// `allow_unencrypted` is explicitly set (enforcing encrypt-before-reveal by default).
    pub fn export_hd_mnemonic(
        &self,
        allow_unencrypted: bool,
    ) -> Result<(Zeroizing<String>, HdPublicMeta), WalletError> {
        if self.is_encrypted() {
            self.require_unlocked_ref()?;
        } else if !allow_unencrypted {
            return Err(WalletError::InvalidData(
                "encrypt the wallet before backing up your recovery phrase (encryptwallet rotates unbacked pre-encryption seeds)",
            ));
        }
        let seed = self
            .hd_seed
            .as_ref()
            .ok_or(WalletError::InvalidData("wallet does not have an HD seed"))?;
        seed.verify_entropy_consistency().map_err(|_| {
            WalletError::InvalidData("HD seed entropy does not match stored master seed")
        })?;
        let meta = self
            .hd_meta
            .clone()
            .ok_or(WalletError::InvalidData("wallet HD metadata missing"))?;
        let mnemonic = seed
            .mnemonic_words()
            .map_err(|_| WalletError::InvalidData("failed to encode HD mnemonic"))?;
        Ok((mnemonic, meta))
    }

    /// Exports any retired pre-encryption BIP-39 recovery phrases stored in this wallet (H3)
    /// under the same unlocked / `allow_unencrypted` guard as `export_hd_mnemonic`.
    pub fn export_retired_hd_mnemonics(
        &self,
        allow_unencrypted: bool,
    ) -> Result<Vec<(Zeroizing<String>, RetiredHdSeedInfo)>, WalletError> {
        if self.is_encrypted() {
            self.require_unlocked_ref()?;
        } else if !allow_unencrypted {
            return Err(WalletError::InvalidData(
                "encrypt the wallet before exporting recovery phrases",
            ));
        }
        let mut out = Vec::with_capacity(self.retired_hd_seeds.len());
        for seed in &self.retired_hd_seeds {
            seed.verify_entropy_consistency().map_err(|_| {
                WalletError::InvalidData(
                    "retired HD seed entropy does not match stored master seed",
                )
            })?;
            let mnemonic = seed
                .mnemonic_words()
                .map_err(|_| WalletError::InvalidData("failed to encode retired HD mnemonic"))?;
            let info = RetiredHdSeedInfo {
                fingerprint: format!(
                    "{:02x}{:02x}{:02x}{:02x}",
                    seed.fingerprint[0],
                    seed.fingerprint[1],
                    seed.fingerprint[2],
                    seed.fingerprint[3]
                ),
                has_passphrase: seed.has_passphrase,
            };
            out.push((mnemonic, info));
        }
        Ok(out)
    }

    /// Records that the operator verified and backed up the active HD seed phrase.
    /// Requires the wallet to be unlocked when encrypted so the v17 security index MAC
    /// authenticates `seed_backed_up` (M3).
    pub fn confirm_hd_seed_backup(&mut self) -> Result<(), WalletError> {
        self.require_unlocked()?;
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to confirm seed backup while wallet integrity alert is active",
            ));
        }
        let Some(meta) = self.hd_meta.as_mut() else {
            return Err(WalletError::InvalidData("wallet does not have an HD seed"));
        };
        if meta.seed_backed_up {
            return Ok(());
        }
        meta.seed_backed_up = true;
        if let Err(err) = self.save() {
            if let Some(meta) = self.hd_meta.as_mut() {
                meta.seed_backed_up = false;
            }
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    /// Derives the domain-separated 32-byte Post Quantum Vault master seed from the active HD
    /// seed when unlocked, returning `Ok(None)` if this wallet has no active HD seed.
    pub fn derive_hd_pq_master_seed(&self) -> Result<Option<Zeroizing<[u8; 32]>>, WalletError> {
        if self.is_encrypted() {
            self.require_unlocked_ref()?;
        }
        Ok(self
            .hd_seed
            .as_ref()
            .map(HdMasterSeed::derive_pq_master_seed))
    }

    /// Derives the domain-separated 32-byte SSP co-signer sub-seed from the active HD seed when
    /// unlocked, returning `Ok(None)` if this wallet has no active HD seed (M6).
    pub fn derive_hd_ssp_seed(&self) -> Result<Option<Zeroizing<[u8; 32]>>, WalletError> {
        if self.is_encrypted() {
            self.require_unlocked_ref()?;
        }
        Ok(self.hd_seed.as_ref().map(HdMasterSeed::derive_ssp_seed))
    }

    /// Derives a deterministic FluxNode identity private key (`fluxnodeprivkey`) bound to
    /// `(txid, vout)` from the unified HD seed matching `expected_fingerprint_hex` (checking
    /// the active HD seed first and then `retired_hd_seeds` so `encryptwallet` seed rotation
    /// never silently changes a deployed Standard node's identity key).
    ///
    /// When `expected_fingerprint_hex` is `Some(fp)` and neither the active nor any retired HD
    /// seed matches `fp`, returns `Ok(HdFluxnodeKeyLookup::FingerprintMismatch)` so callers
    /// refuse to start with a mismatched key instead of silently sending a wrong pubkey.
    pub fn derive_hd_fluxnode_identity_key_for_fingerprint(
        &self,
        expected_fingerprint_hex: Option<&str>,
        txid: &fluxd_consensus::Hash256,
        vout: u32,
    ) -> Result<HdFluxnodeKeyLookup, WalletError> {
        if self.is_encrypted() {
            self.require_unlocked_ref()?;
        }
        if let Some(expected_fp) = expected_fingerprint_hex.filter(|s| !s.is_empty()) {
            if let Some(seed) = self.hd_seed.as_ref() {
                if seed.fingerprint_hex().eq_ignore_ascii_case(expected_fp) {
                    let key = seed.derive_fluxnode_identity_key(txid, vout).map_err(|_| {
                        WalletError::InvalidData("HD FluxNode identity key derivation failed")
                    })?;
                    return Ok(HdFluxnodeKeyLookup::Found {
                        key,
                        retired: false,
                    });
                }
            }
            for retired in &self.retired_hd_seeds {
                if retired.fingerprint_hex().eq_ignore_ascii_case(expected_fp) {
                    let key = retired
                        .derive_fluxnode_identity_key(txid, vout)
                        .map_err(|_| {
                            WalletError::InvalidData("HD FluxNode identity key derivation failed")
                        })?;
                    return Ok(HdFluxnodeKeyLookup::Found { key, retired: true });
                }
            }
            return Ok(HdFluxnodeKeyLookup::FingerprintMismatch {
                expected: expected_fp.to_ascii_lowercase(),
            });
        }
        match self.hd_seed.as_ref() {
            Some(seed) => {
                let key = seed.derive_fluxnode_identity_key(txid, vout).map_err(|_| {
                    WalletError::InvalidData("HD FluxNode identity key derivation failed")
                })?;
                Ok(HdFluxnodeKeyLookup::Found {
                    key,
                    retired: false,
                })
            }
            None => Ok(HdFluxnodeKeyLookup::NoHdSeed),
        }
    }

    /// Derives a probe range `[start_index, start_index + count)` of compressed P2PKH key hashes
    /// from the active HD seed without mutating `self.keys` or writing to disk (NEW-2).
    pub fn derive_hd_probe_hashes(
        &self,
        is_change: bool,
        start_index: u32,
        count: u32,
    ) -> Result<Vec<(u32, [u8; 20])>, WalletError> {
        self.require_unlocked_ref()?;
        let Some(hd_seed) = self.hd_seed.as_ref() else {
            return Ok(Vec::new());
        };
        hd_seed
            .derive_transparent_key_hashes(is_change, start_index, count)
            .map_err(|_| WalletError::InvalidData("HD transparent key derivation failed"))
    }

    /// Promotes or derives a batch of BIP-44 receive (`is_change == false`) or change
    /// (`is_change == true`) keys in `[start_index, start_index + count)` into `self.keys`
    /// during iterative gap-limit discovery (M5). Returns `(index, key_hash)` pairs for the
    /// requested range so callers can check chainstate activity.
    pub fn extend_hd_discovery_range(
        &mut self,
        is_change: bool,
        start_index: u32,
        count: u32,
    ) -> Result<Vec<(u32, [u8; 20])>, WalletError> {
        self.require_unlocked()?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let end_index = start_index
            .checked_add(count)
            .ok_or(WalletError::InvalidData("HD discovery index overflow"))?;
        if end_index > MAX_HD_DISCOVERY_LIMIT || end_index > MAX_UNHARDENED_HD_INDEX {
            return Err(WalletError::InvalidData(
                "HD discovery index exceeds maximum limit",
            ));
        }
        let hd_seed = self
            .hd_seed
            .clone()
            .ok_or(WalletError::InvalidData("wallet does not have an HD seed"))?;
        if self.hd_meta.is_none() {
            return Err(WalletError::InvalidData("wallet HD metadata missing"));
        }

        let prev_keys = self.keys.clone();
        let prev_keypool = self.keypool.clone();
        let prev_change = self.change_key_hashes.clone();
        let prev_meta = self.hd_meta.clone();

        let mut in_keys: HashSet<[u8; 20]> = self.keys.iter().map(|k| k.key_hash).collect();
        let mut results = Vec::with_capacity(count as usize);
        let mut max_next_idx = if is_change {
            self.hd_meta
                .as_ref()
                .map(|m| m.next_change_index)
                .unwrap_or(0)
        } else {
            self.hd_meta
                .as_ref()
                .map(|m| m.next_receive_index)
                .unwrap_or(0)
        };
        let mut mutated = false;

        for idx in start_index..end_index {
            let (secret, used_idx) = hd_seed
                .derive_transparent_key(is_change, idx)
                .map_err(|_| WalletError::InvalidData("HD transparent key derivation failed"))?;
            let key = WalletKey::from_secret(*secret, true)?;
            let hash = key.key_hash;
            results.push((used_idx, hash));
            if !in_keys.contains(&hash) {
                if let Some(pos) = self.keypool.iter().position(|e| e.key.key_hash == hash) {
                    if let Some(entry) = self.keypool.remove(pos) {
                        self.keys.push(entry.key);
                    }
                } else {
                    self.keys.push(key);
                }
                in_keys.insert(hash);
                if is_change {
                    self.change_key_hashes.insert(hash);
                }
                mutated = true;
            } else if is_change && self.change_key_hashes.insert(hash) {
                mutated = true;
            }
            let next_after = used_idx
                .checked_add(1)
                .filter(|&v| v <= MAX_UNHARDENED_HD_INDEX)
                .ok_or(WalletError::InvalidData(
                    "HD key derivation index exhausted",
                ))?;
            if next_after > max_next_idx {
                max_next_idx = next_after;
            }
        }

        if let Some(meta) = self.hd_meta.as_mut() {
            if is_change {
                if max_next_idx > meta.next_change_index {
                    meta.next_change_index = max_next_idx;
                    mutated = true;
                }
            } else if max_next_idx > meta.next_receive_index {
                meta.next_receive_index = max_next_idx;
                mutated = true;
            }
        }

        if !is_change && self.keypool.len() < DEFAULT_KEYPOOL_SIZE {
            if let Err(err) = self.ensure_keypool_minimum(DEFAULT_KEYPOOL_SIZE) {
                self.keys = prev_keys;
                self.keypool = prev_keypool;
                self.change_key_hashes = prev_change;
                self.hd_meta = prev_meta;
                return Err(err);
            }
            mutated = true;
        }

        if mutated {
            if let Err(err) = self.save() {
                self.keys = prev_keys;
                self.keypool = prev_keypool;
                self.change_key_hashes = prev_change;
                self.hd_meta = prev_meta;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
        }

        Ok(results)
    }

    /// Writes an atomic `0o600` pre-restore backup of `wallet.dat` (and any sidecar files) into
    /// `<data_dir>/backups/` before destructive seed replacement (M4).
    fn create_pre_restore_backup(&self) -> Result<Option<String>, WalletError> {
        self.create_named_backup("pre-restore")
    }

    /// Writes an atomic `0o600` backup of `wallet.dat` (and any sidecar files) into
    /// `<data_dir>/backups/` tagged with `prefix` (for example `"pre-restore"` or `"pre-hd-upgrade"`).
    fn create_named_backup(&self, prefix: &str) -> Result<Option<String>, WalletError> {
        let data_dir = self.data_dir();
        let wallet_exists = self.path.exists();
        let sidecar_names = [
            "pq_vault.json",
            "ssp_vault.json",
            "pq_timelock_vaults.json",
            "coin_control.json",
            "fluxnodes.json",
        ];
        let existing_sidecars: Vec<(&str, PathBuf)> = sidecar_names
            .iter()
            .filter_map(|&name| {
                let p = data_dir.join(name);
                p.exists().then_some((name, p))
            })
            .collect();
        if !wallet_exists && existing_sidecars.is_empty() {
            return Ok(None);
        }

        let backups_dir = data_dir.join("backups");
        ensure_private_backup_dir(&backups_dir)?;

        static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);
        let ts = current_unix_seconds();
        let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stamp = format!("{ts}-{}-{}", std::process::id(), seq);

        let mut wallet_backup_path = None;
        if wallet_exists {
            let src_meta = fs::symlink_metadata(&self.path)?;
            if src_meta.file_type().is_symlink() {
                return Err(WalletError::InvalidData(
                    "refusing to back up symlinked wallet.dat before wallet migration",
                ));
            }
            let bytes = Zeroizing::new(fs::read(&self.path)?);
            let dest = backups_dir.join(format!("wallet-{prefix}-{stamp}.dat"));
            write_private_file_new_in_existing_dir(&dest, &bytes)?;
            wallet_backup_path = Some(dest.display().to_string());
        }

        for (name, src_path) in existing_sidecars {
            if let Ok(meta) = fs::symlink_metadata(&src_path) {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
                let bytes = Zeroizing::new(fs::read(&src_path)?);
                let dest = backups_dir.join(format!("{prefix}-{stamp}-{name}"));
                write_private_file_new_in_existing_dir(&dest, &bytes)?;
            }
        }

        Ok(wallet_backup_path)
    }

    /// Non-destructively upgrades a legacy pre-0.2.0 wallet (one with no HD master seed) to a
    /// unified 24-word BIP-39 HD wallet.
    ///
    /// Preserves all existing transparent keys, Sapling keys, labels, watch-only scripts, and
    /// transaction history while marking pre-existing transparent keys as standalone (`imported`),
    /// replacing the unused look-ahead keypool with fresh HD-derived keys, placing HD Sapling
    /// account 0 at index 0 if Sapling keys exist, and realigning any empty/unpaired PQ and SSP
    /// sidecars to the new HD seed. Always writes an atomic `0o600` backup first.
    ///
    /// Callers must hold locks in strict order: `pq_vault_lock` -> `ssp_vault_lock` -> `wallet`.
    pub fn upgrade_legacy_to_hd_seed(&mut self) -> Result<HdLegacyUpgradeSummary, WalletError> {
        self.require_unlocked()?;
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to upgrade wallet while wallet integrity alert is active",
            ));
        }
        if self.hd_seed.is_some() || self.hd_meta.is_some() {
            return Err(WalletError::InvalidData("wallet already has an HD seed"));
        }

        let backup_path = self.create_named_backup("pre-hd-upgrade")?;

        let prev_hd_meta = self.hd_meta.clone();
        let prev_hd_seed = self.hd_seed.clone();
        let prev_keypool = self.keypool.clone();
        let prev_sapling_keys = self.sapling_keys.clone();
        let prev_imported = self.imported_key_hashes.clone();
        let legacy_transparent_keys_preserved = self.keys.len();
        let legacy_sapling_keys_preserved = self.sapling_keys.len();

        let fresh_seed = HdMasterSeed::generate_new("")
            .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
        let mut fresh_meta = HdPublicMeta {
            scheme_id: fresh_seed.scheme_id,
            fingerprint: fresh_seed.fingerprint,
            birthday_height: 0,
            next_receive_index: 0,
            next_change_index: 0,
            has_passphrase: false,
            seed_backed_up: false,
        };
        let fingerprint = fresh_meta.fingerprint_hex();

        let mut staged_imported = self.imported_key_hashes.clone();
        for key in &self.keys {
            staged_imported.insert(key.key_hash);
        }

        let mut staged_sapling_keys = self.sapling_keys.clone();
        if !staged_sapling_keys.is_empty() {
            let hd_extsk = fresh_seed
                .derive_sapling_extsk(0)
                .map_err(|_| WalletError::InvalidData("HD Sapling ZIP-32 derivation failed"))?;
            let hd_extfvk = sapling_extfvk_from_extsk(&hd_extsk)?;
            if !staged_sapling_keys
                .iter()
                .any(|entry| entry.extfvk == hd_extfvk)
            {
                staged_sapling_keys.insert(
                    0,
                    SaplingKeyEntry {
                        extfvk: hd_extfvk,
                        extsk: Some(*hd_extsk),
                        next_diversifier_index: [0u8; 11],
                    },
                );
            }
        }

        let target_keypool = self.keypool.len().max(if self.is_encrypted() {
            DEFAULT_KEYPOOL_SIZE
        } else {
            0
        });
        let mut staged_keypool = VecDeque::with_capacity(target_keypool);
        if target_keypool > 0 {
            let mut existing: HashSet<[u8; 20]> = self.keys.iter().map(|k| k.key_hash).collect();
            let now = current_unix_seconds();
            while staged_keypool.len() < target_keypool {
                let mut idx = fresh_meta.next_receive_index;
                let key = loop {
                    if idx > MAX_UNHARDENED_HD_INDEX {
                        return Err(WalletError::InvalidData(
                            "HD key derivation index exhausted",
                        ));
                    }
                    let (secret, used_idx) =
                        fresh_seed.derive_transparent_key(false, idx).map_err(|_| {
                            WalletError::InvalidData("HD transparent key derivation failed")
                        })?;
                    idx = used_idx
                        .checked_add(1)
                        .filter(|&v| v <= MAX_UNHARDENED_HD_INDEX)
                        .ok_or(WalletError::InvalidData(
                            "HD key derivation index exhausted",
                        ))?;
                    let k = WalletKey::from_secret(*secret, true)?;
                    if existing.insert(k.key_hash) {
                        fresh_meta.next_receive_index = idx;
                        break k;
                    }
                };
                staged_keypool.push_back(KeyPoolEntry {
                    key,
                    created_at: now,
                });
            }
        }
        let keypool_keys_derived = staged_keypool.len();

        self.hd_meta = Some(fresh_meta);
        self.hd_seed = Some(fresh_seed);
        self.keypool = staged_keypool;
        self.sapling_keys = staged_sapling_keys;
        self.imported_key_hashes = staged_imported;

        if let Err(err) = self.save() {
            self.hd_meta = prev_hd_meta;
            self.hd_seed = prev_hd_seed;
            self.keypool = prev_keypool;
            self.sapling_keys = prev_sapling_keys;
            self.imported_key_hashes = prev_imported;
            return Err(err);
        }

        // Realign empty/unpaired sidecar stores so future PQ/SSP vaults derive from the new HD
        // seed while leaving any funded PQ vaults or paired SSP vaults untouched.
        let data_dir = self.data_dir();
        if let Err(err) = crate::pq_vault::reset_empty_pq_vault_for_hd_restore(&data_dir, self) {
            log_warn!("Could not realign empty PQ vault sidecar after legacy HD upgrade: {err}");
        }
        if let Err(err) = crate::ssp::reset_empty_ssp_vault_for_hd_restore(&data_dir, self) {
            log_warn!("Could not realign empty SSP vault sidecar after legacy HD upgrade: {err}");
        }

        self.revision = self.revision.saturating_add(1);
        Ok(HdLegacyUpgradeSummary {
            fingerprint,
            legacy_transparent_keys_preserved,
            legacy_sapling_keys_preserved,
            keypool_keys_derived,
            backup_path,
        })
    }

    /// Restores this wallet from a valid 12/15/18/21/24-word BIP-39 seed phrase and optional
    /// ASCII 25th-word passphrase, deriving BIP-44 receive/change gap-limit keys and ZIP-32
    /// Sapling spending key (`m/32'/19167'/0'`). Refuses to overwrite a populated wallet unless
    /// `force` is `true`, and always creates a `0o600` pre-restore backup in `backups/` first (M4).
    pub fn restore_from_hd_mnemonic(
        &mut self,
        mnemonic: &str,
        passphrase: &str,
        birthday_height: i32,
        gap_limit: u32,
        force: bool,
    ) -> Result<HdRestoreSummary, WalletError> {
        self.require_unlocked()?;
        if !force && self.has_populated_state() {
            return Err(WalletError::InvalidData(
                "wallet already has addresses, transactions, or vault sidecars; pass force=true after backing up",
            ));
        }
        let clamped_gap = if gap_limit == 0 {
            DEFAULT_HD_GAP_LIMIT
        } else if gap_limit > MAX_HD_GAP_LIMIT {
            return Err(WalletError::InvalidData(
                "HD restore gap_limit exceeds maximum (1000)",
            ));
        } else {
            gap_limit
        };
        let new_seed = HdMasterSeed::from_mnemonic(mnemonic, passphrase).map_err(|_| {
            WalletError::InvalidData(
                "invalid BIP-39 seed phrase or passphrase (ASCII printable characters only)",
            )
        })?;
        let new_birthday = birthday_height.max(0);

        // M4: Always create a 0600 pre-restore backup before replacing wallet state on disk.
        let backup_path = self.create_pre_restore_backup()?;

        // Derive BIP-44 receive + change look-ahead keys and ZIP-32 Sapling account 0.
        let mut new_keys = Vec::with_capacity((clamped_gap as usize) * 2);
        let mut new_change_hashes = BTreeSet::new();
        let mut seen_hashes = HashSet::with_capacity((clamped_gap as usize) * 2);
        let mut next_recv = 0u32;
        for _ in 0..clamped_gap {
            let (secret, used) = new_seed
                .derive_transparent_key(false, next_recv)
                .map_err(|_| WalletError::InvalidData("HD receive key derivation failed"))?;
            next_recv = used
                .checked_add(1)
                .filter(|&v| v <= MAX_UNHARDENED_HD_INDEX)
                .ok_or(WalletError::InvalidData(
                    "HD receive key derivation index exhausted",
                ))?;
            let key = WalletKey::from_secret(*secret, true)?;
            if seen_hashes.insert(key.key_hash) {
                new_keys.push(key);
            }
        }
        let mut next_change = 0u32;
        for _ in 0..clamped_gap {
            let (secret, used) = new_seed
                .derive_transparent_key(true, next_change)
                .map_err(|_| WalletError::InvalidData("HD change key derivation failed"))?;
            next_change = used
                .checked_add(1)
                .filter(|&v| v <= MAX_UNHARDENED_HD_INDEX)
                .ok_or(WalletError::InvalidData(
                    "HD change key derivation index exhausted",
                ))?;
            let key = WalletKey::from_secret(*secret, true)?;
            if seen_hashes.insert(key.key_hash) {
                new_change_hashes.insert(key.key_hash);
                new_keys.push(key);
            }
        }

        let mut new_keypool = VecDeque::with_capacity(DEFAULT_KEYPOOL_SIZE);
        for _ in 0..DEFAULT_KEYPOOL_SIZE {
            let (secret, used) = new_seed
                .derive_transparent_key(false, next_recv)
                .map_err(|_| WalletError::InvalidData("HD keypool derivation failed"))?;
            next_recv = used
                .checked_add(1)
                .filter(|&v| v <= MAX_UNHARDENED_HD_INDEX)
                .ok_or(WalletError::InvalidData(
                    "HD keypool derivation index exhausted",
                ))?;
            let key = WalletKey::from_secret(*secret, true)?;
            if seen_hashes.insert(key.key_hash) {
                new_keypool.push_back(KeyPoolEntry {
                    key,
                    created_at: current_unix_seconds(),
                });
            }
        }

        let sapling_extsk = new_seed
            .derive_sapling_extsk(0)
            .map_err(|_| WalletError::InvalidData("HD Sapling ZIP-32 derivation failed"))?;
        let sapling_extfvk = sapling_extfvk_from_extsk(&sapling_extsk)?;
        let new_sapling_keys = vec![SaplingKeyEntry {
            extfvk: sapling_extfvk,
            extsk: Some(*sapling_extsk),
            next_diversifier_index: [0u8; 11],
        }];

        let new_meta = HdPublicMeta {
            scheme_id: new_seed.scheme_id,
            fingerprint: new_seed.fingerprint,
            birthday_height: new_birthday,
            next_receive_index: next_recv,
            next_change_index: next_change,
            has_passphrase: new_seed.has_passphrase,
            seed_backed_up: true,
        };
        let summary = HdRestoreSummary {
            fingerprint: new_meta.fingerprint_hex(),
            birthday_height: new_birthday,
            receive_keys_derived: clamped_gap,
            change_keys_derived: clamped_gap,
            sapling_restored: true,
            has_passphrase: new_meta.has_passphrase,
            backup_path,
        };

        // Preserve rollback state in case atomic save fails.
        let prev_keys = std::mem::replace(&mut self.keys, new_keys);
        let prev_keypool = std::mem::replace(&mut self.keypool, new_keypool);
        let prev_change = std::mem::replace(&mut self.change_key_hashes, new_change_hashes);
        let prev_imported = std::mem::take(&mut self.imported_key_hashes);
        let prev_sapling_keys = std::mem::replace(&mut self.sapling_keys, new_sapling_keys);
        let prev_hd_meta = self.hd_meta.replace(new_meta);
        let prev_hd_seed = self.hd_seed.replace(new_seed);
        let prev_retired = std::mem::take(&mut self.retired_hd_seeds);
        let prev_retired_fps = std::mem::take(&mut self.retired_hd_fingerprints);
        let prev_tx_history = std::mem::take(&mut self.tx_history);
        let prev_tx_received = std::mem::take(&mut self.tx_received_at);
        let prev_tx_store = std::mem::take(&mut self.tx_store);
        let prev_tx_values = std::mem::take(&mut self.tx_values);
        let prev_sapling_notes = std::mem::take(&mut self.sapling_notes);
        let prev_sapling_tree =
            std::mem::replace(&mut self.sapling_tree, SaplingCommitmentTree::empty());
        let prev_sapling_witnesses = std::mem::take(&mut self.sapling_witnesses);
        let prev_scan_height = self.sapling_scan_height;
        let prev_scan_hash = self.sapling_scan_hash;
        let prev_next_pos = self.sapling_next_position;
        self.sapling_scan_height = -1;
        self.sapling_scan_hash = [0u8; 32];
        self.sapling_next_position = 0;

        if let Err(err) = self.save() {
            self.keys = prev_keys;
            self.keypool = prev_keypool;
            self.change_key_hashes = prev_change;
            self.imported_key_hashes = prev_imported;
            self.sapling_keys = prev_sapling_keys;
            self.hd_meta = prev_hd_meta;
            self.hd_seed = prev_hd_seed;
            self.retired_hd_seeds = prev_retired;
            self.retired_hd_fingerprints = prev_retired_fps;
            self.tx_history = prev_tx_history;
            self.tx_received_at = prev_tx_received;
            self.tx_store = prev_tx_store;
            self.tx_values = prev_tx_values;
            self.sapling_notes = prev_sapling_notes;
            self.sapling_tree = prev_sapling_tree;
            self.sapling_witnesses = prev_sapling_witnesses;
            self.sapling_scan_height = prev_scan_height;
            self.sapling_scan_hash = prev_scan_hash;
            self.sapling_next_position = prev_next_pos;
            return Err(err);
        }

        // H4: Rotate any empty/unpaired sidecar stores so future PQ/SSP vaults align with the
        // restored HD seed, while leaving funded PQ vaults or paired SSP vaults untouched.
        let data_dir = self.data_dir();
        if let Err(err) = crate::pq_vault::reset_empty_pq_vault_for_hd_restore(&data_dir, self) {
            log_warn!("Could not realign empty PQ vault sidecar after HD restore: {err}");
        }
        if let Err(err) = crate::ssp::reset_empty_ssp_vault_for_hd_restore(&data_dir, self) {
            log_warn!("Could not realign empty SSP vault sidecar after HD restore: {err}");
        }

        self.orphaned_transparent_keys.clear();
        self.orphaned_sapling_keys.clear();
        self.integrity_alert = None;
        self.revision = self.revision.saturating_add(1);
        Ok(summary)
    }

    #[cfg(test)]
    pub(crate) fn uses_wrapped_dek(&self) -> bool {
        self.encrypted_secrets
            .as_ref()
            .is_some_and(|enc| enc.wrapped_dek.is_some())
    }

    #[cfg(test)]
    pub(crate) fn clear_hd_seed_for_legacy_test(&mut self) {
        self.hd_seed = None;
        self.hd_meta = None;
        self.retired_hd_seeds.clear();
        self.retired_hd_fingerprints.clear();
        let _ = self.save();
    }

    fn can_generate_keys(&self) -> bool {
        !self.is_encrypted() || self.unlocked_key.is_some()
    }

    pub fn require_unlocked_mut(&mut self) -> Result<(), WalletError> {
        self.require_unlocked()
    }

    pub fn require_unlocked_ref(&self) -> Result<(), WalletError> {
        if !self.is_encrypted() {
            return Ok(());
        }
        if self.unlocked_key.is_none()
            || self.unlocked_until == 0
            || current_unix_seconds() >= self.unlocked_until
        {
            return Err(WalletError::WalletLocked);
        }
        Ok(())
    }

    /// Encrypts a secret string under an explicit 32-byte wallet master key.
    pub fn seal_secret_with_key(
        network: Network,
        key: &[u8; 32],
        aad_label: &[u8],
        plaintext: &[u8],
    ) -> Result<String, WalletError> {
        let mut nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
        crate::crypto_rng::fill_os_random(&mut nonce)
            .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
        let cipher = ChaCha20Poly1305::new_from_slice(key)
            .map_err(|_| WalletError::InvalidData("invalid wallet encryption key"))?;
        let mut aad = Vec::with_capacity(aad_label.len() + 16);
        aad.extend_from_slice(aad_label);
        aad.extend_from_slice(&wallet_secrets_aad(network));
        let ct = cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| WalletError::InvalidData("external secret encryption failed"))?;
        Ok(format!(
            "enc:v1:{}:{}",
            crate::ssp::hex_encode(&nonce),
            crate::ssp::hex_encode(&ct)
        ))
    }

    /// Decrypts a secret string sealed with `seal_secret_with_key`.
    pub fn unseal_secret_with_key(
        network: Network,
        key: &[u8; 32],
        aad_label: &[u8],
        encoded: &str,
    ) -> Result<Vec<u8>, WalletError> {
        let rest = encoded
            .strip_prefix("enc:v1:")
            .ok_or(WalletError::InvalidData("invalid sealed secret prefix"))?;
        let (nonce_hex, ct_hex) = rest
            .split_once(':')
            .ok_or(WalletError::InvalidData("invalid sealed secret format"))?;
        let nonce_bytes = crate::ssp::hex_decode(nonce_hex)
            .map_err(|_| WalletError::InvalidData("invalid sealed secret nonce"))?;
        let nonce_arr: [u8; WALLET_ENCRYPTION_NONCE_BYTES] = nonce_bytes
            .try_into()
            .map_err(|_| WalletError::InvalidData("invalid sealed secret nonce len"))?;
        let ct = crate::ssp::hex_decode(ct_hex)
            .map_err(|_| WalletError::InvalidData("invalid sealed secret ciphertext"))?;
        let cipher = ChaCha20Poly1305::new_from_slice(key)
            .map_err(|_| WalletError::InvalidData("invalid wallet encryption key"))?;
        let mut aad = Vec::with_capacity(aad_label.len() + 16);
        aad.extend_from_slice(aad_label);
        aad.extend_from_slice(&wallet_secrets_aad(network));
        cipher
            .decrypt(
                (&nonce_arr).into(),
                Payload {
                    msg: &ct,
                    aad: &aad,
                },
            )
            .map_err(|_| WalletError::IncorrectPassphrase)
    }

    /// Encrypts a secret string under the unlocked wallet master key when `wallet.dat` is
    /// encrypted. Returns `Ok(None)` if the wallet is not encrypted.
    pub fn seal_external_secret(
        &self,
        aad_label: &[u8],
        plaintext: &[u8],
    ) -> Result<Option<String>, WalletError> {
        if !self.is_encrypted() {
            return Ok(None);
        }
        self.require_unlocked_ref()?;
        let key = self.unlocked_key.ok_or(WalletError::WalletLocked)?;
        Self::seal_secret_with_key(self.network, &key, aad_label, plaintext).map(Some)
    }

    /// Decrypts a secret string sealed with `seal_external_secret`.
    pub fn unseal_external_secret(
        &self,
        aad_label: &[u8],
        encoded: &str,
    ) -> Result<Vec<u8>, WalletError> {
        self.require_unlocked_ref()?;
        let key = self.unlocked_key.ok_or(WalletError::WalletLocked)?;
        Self::unseal_secret_with_key(self.network, &key, aad_label, encoded)
    }

    /// Computes a domain-separated 32-byte HMAC-SHA256 authentication tag using an explicit
    /// 32-byte wallet DEK to protect encrypted sidecar files against tampering and plaintext
    /// downgrade attacks (M1).
    pub fn compute_sidecar_mac_with_key(
        network: Network,
        dek: &[u8; 32],
        domain_label: &[u8],
        payload: &[u8],
    ) -> [u8; 32] {
        let mut key_msg = Vec::with_capacity(domain_label.len() + 24);
        key_msg.extend_from_slice(domain_label);
        key_msg.extend_from_slice(&wallet_secrets_aad(network));
        let mac_key = Zeroizing::new(hmac_sha256(dek, &key_msg));
        hmac_sha256(&*mac_key, payload)
    }

    /// Computes a sidecar integrity MAC using the currently unlocked wallet DEK, or returns
    /// `Ok(None)` when the wallet is unencrypted.
    pub fn compute_sidecar_mac(
        &self,
        domain_label: &[u8],
        payload: &[u8],
    ) -> Result<Option<[u8; 32]>, WalletError> {
        if !self.is_encrypted() {
            return Ok(None);
        }
        self.require_unlocked_ref()?;
        let key = self.unlocked_key.ok_or(WalletError::WalletLocked)?;
        Ok(Some(Self::compute_sidecar_mac_with_key(
            self.network,
            &key,
            domain_label,
            payload,
        )))
    }

    fn require_unlocked(&mut self) -> Result<(), WalletError> {
        self.lock_if_expired();
        if !self.is_encrypted() {
            return Ok(());
        }
        if self.unlocked_key.is_none() || self.unlocked_until == 0 {
            return Err(WalletError::WalletLocked);
        }
        Ok(())
    }

    fn lock_if_expired(&mut self) {
        if !self.is_encrypted()
            || self.unlocked_until == 0
            || self.unlocked_until == WALLET_UNLOCK_NO_TIMEOUT
        {
            return;
        }
        if current_unix_seconds() >= self.unlocked_until {
            self.lock_inner();
        }
    }

    fn lock_inner(&mut self) {
        self.unlocked_until = 0;
        self.unlock_generation = self.unlock_generation.saturating_add(1);
        if let Some(key) = self.unlocked_key.as_mut() {
            key.zeroize();
        }
        self.unlocked_key = None;
        for key in &mut self.keys {
            if let Some(secret) = key.secret.as_mut() {
                secret.zeroize();
            }
            key.secret = None;
        }
        for entry in &mut self.keypool {
            if let Some(secret) = entry.key.secret.as_mut() {
                secret.zeroize();
            }
            entry.key.secret = None;
        }
        for entry in &mut self.sapling_keys {
            if let Some(extsk) = entry.extsk.as_mut() {
                extsk.zeroize();
            }
            entry.extsk = None;
        }
        self.hd_seed = None;
        self.retired_hd_seeds.clear();
    }

    pub fn walletlock(&mut self) -> Result<(), WalletError> {
        if !self.is_encrypted() {
            return Err(WalletError::WalletNotEncrypted);
        }
        self.lock_inner();
        Ok(())
    }

    pub fn encryptwallet(&mut self, passphrase: &str) -> Result<(), WalletError> {
        if self.is_encrypted() {
            return Err(WalletError::WalletAlreadyEncrypted);
        }
        validate_new_wallet_passphrase(passphrase)?;

        // L2 + H3: Stage all seed, keypool, and Sapling updates in local variables BEFORE mutating
        // `self` so any early error leaves in-memory wallet state untouched.
        // H3: If the operator already restored or confirmed backup of the active HD seed
        // (`seed_backed_up == true`), preserve that seed (including any 25th-word passphrase)
        // instead of silently rotating it away. Only unbacked auto-generated pre-encryption seeds
        // are rotated (M2) so plaintext seeds are never used for future receives.
        let data_dir = self.data_dir();
        let prev_hd_meta = self.hd_meta.clone();
        let prev_hd_seed = self.hd_seed.clone();
        let prev_retired = self.retired_hd_seeds.clone();
        let prev_retired_fps = self.retired_hd_fingerprints.clone();
        let prev_keypool = self.keypool.clone();
        let prev_sapling_keys = self.sapling_keys.clone();
        let prev_imported = self.imported_key_hashes.clone();
        let prev_sidecars_sealed = self.sidecars_sealed;
        let prev_header_mac = self.header_mac;
        let prev_keypool_len = self.keypool.len();

        let mut staged_hd_seed = self.hd_seed.clone();
        let mut staged_hd_meta = self.hd_meta.clone();
        let mut staged_retired = self.retired_hd_seeds.clone();
        let mut staged_retired_fps = self.retired_hd_fingerprints.clone();
        let mut staged_sapling_keys = self.sapling_keys.clone();
        let mut staged_imported = self.imported_key_hashes.clone();
        let mut rotated_hd_info: Option<(
            Option<String>,
            Zeroizing<[u8; 32]>,
            Zeroizing<[u8; 32]>,
            String,
        )> = None;

        if let Some(old_seed) = staged_hd_seed.clone() {
            let preserve_seed = staged_hd_meta.as_ref().is_some_and(|m| m.seed_backed_up);
            if !preserve_seed {
                let old_fp_hex = format!(
                    "{:02x}{:02x}{:02x}{:02x}",
                    old_seed.fingerprint[0],
                    old_seed.fingerprint[1],
                    old_seed.fingerprint[2],
                    old_seed.fingerprint[3]
                );
                let pre_enc_used = !self.keys.is_empty()
                    || !self.sapling_keys.is_empty()
                    || crate::pq_vault::has_populated_vaults(&data_dir)
                    || crate::ssp::has_populated_state(&data_dir)
                    || crate::fluxnode_manager::has_populated_nodes(&data_dir);
                if pre_enc_used
                    && !staged_retired
                        .iter()
                        .any(|s| s.fingerprint == old_seed.fingerprint)
                {
                    staged_retired_fps.push((old_seed.fingerprint, old_seed.has_passphrase));
                    staged_retired.push(old_seed);
                }
                let fresh_seed = HdMasterSeed::generate_new("")
                    .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
                let birthday = staged_hd_meta
                    .as_ref()
                    .map(|m| m.birthday_height)
                    .unwrap_or(0);
                let fresh_meta = HdPublicMeta {
                    scheme_id: fresh_seed.scheme_id,
                    fingerprint: fresh_seed.fingerprint,
                    birthday_height: birthday,
                    next_receive_index: 0,
                    next_change_index: 0,
                    has_passphrase: false,
                    seed_backed_up: false,
                };
                let new_fp_hex = fresh_meta.fingerprint_hex();
                let new_pq_seed = fresh_seed.derive_pq_master_seed();
                let new_ssp_seed = fresh_seed.derive_ssp_seed();
                rotated_hd_info = Some((Some(old_fp_hex), new_pq_seed, new_ssp_seed, new_fp_hex));

                if !staged_sapling_keys.is_empty() {
                    let fresh_extsk = fresh_seed.derive_sapling_extsk(0).map_err(|_| {
                        WalletError::InvalidData("HD Sapling ZIP-32 derivation failed")
                    })?;
                    let fresh_extfvk = sapling_extfvk_from_extsk(&fresh_extsk)?;
                    if !staged_sapling_keys
                        .iter()
                        .any(|entry| entry.extfvk == fresh_extfvk)
                    {
                        staged_sapling_keys.insert(
                            0,
                            SaplingKeyEntry {
                                extfvk: fresh_extfvk,
                                extsk: Some(*fresh_extsk),
                                next_diversifier_index: [0u8; 11],
                            },
                        );
                    }
                }
                staged_hd_meta = Some(fresh_meta);
                staged_hd_seed = Some(fresh_seed);
            } else if !staged_sapling_keys.is_empty() {
                // N3: On the preserve-seed path, if an external Sapling key was imported before
                // any HD z-address was created, ensure HD Sapling account 0 sits at index 0 so
                // locked `z_getnewaddress` derives from the preserved HD seed rather than the
                // imported key.
                let hd_extsk = old_seed
                    .derive_sapling_extsk(0)
                    .map_err(|_| WalletError::InvalidData("HD Sapling ZIP-32 derivation failed"))?;
                let hd_extfvk = sapling_extfvk_from_extsk(&hd_extsk)?;
                if let Some(pos) = staged_sapling_keys
                    .iter()
                    .position(|entry| entry.extfvk == hd_extfvk)
                {
                    if pos > 0 {
                        let entry = staged_sapling_keys.remove(pos);
                        staged_sapling_keys.insert(0, entry);
                    }
                } else {
                    staged_sapling_keys.insert(
                        0,
                        SaplingKeyEntry {
                            extfvk: hd_extfvk,
                            extsk: Some(*hd_extsk),
                            next_diversifier_index: [0u8; 11],
                        },
                    );
                }
            }
        } else {
            // Legacy pre-0.2.0 unencrypted wallet with no HD seed yet: initialize a fresh
            // unified 24-word BIP-39 HD seed while preserving all pre-existing keys as standalone
            // keys and realigning any empty legacy PQ/SSP sidecars.
            for key in &self.keys {
                staged_imported.insert(key.key_hash);
            }
            let fresh_seed = HdMasterSeed::generate_new("")
                .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
            let fresh_meta = HdPublicMeta {
                scheme_id: fresh_seed.scheme_id,
                fingerprint: fresh_seed.fingerprint,
                birthday_height: 0,
                next_receive_index: 0,
                next_change_index: 0,
                has_passphrase: false,
                seed_backed_up: false,
            };
            let new_fp_hex = fresh_meta.fingerprint_hex();
            let new_pq_seed = fresh_seed.derive_pq_master_seed();
            let new_ssp_seed = fresh_seed.derive_ssp_seed();
            rotated_hd_info = Some((None, new_pq_seed, new_ssp_seed, new_fp_hex));

            if !staged_sapling_keys.is_empty() {
                let fresh_extsk = fresh_seed
                    .derive_sapling_extsk(0)
                    .map_err(|_| WalletError::InvalidData("HD Sapling ZIP-32 derivation failed"))?;
                let fresh_extfvk = sapling_extfvk_from_extsk(&fresh_extsk)?;
                if !staged_sapling_keys
                    .iter()
                    .any(|entry| entry.extfvk == fresh_extfvk)
                {
                    staged_sapling_keys.insert(
                        0,
                        SaplingKeyEntry {
                            extfvk: fresh_extfvk,
                            extsk: Some(*fresh_extsk),
                            next_diversifier_index: [0u8; 11],
                        },
                    );
                }
            }
            staged_hd_meta = Some(fresh_meta);
            staged_hd_seed = Some(fresh_seed);
        }

        // Build replacement look-ahead keypool in locals before mutating `self`.
        let mut staged_keypool = VecDeque::with_capacity(prev_keypool_len);
        if prev_keypool_len > 0 {
            let mut existing: HashSet<[u8; 20]> = self.keys.iter().map(|k| k.key_hash).collect();
            while staged_keypool.len() < prev_keypool_len {
                let key = if let (Some(hd_seed), Some(hd_meta)) =
                    (staged_hd_seed.as_ref(), staged_hd_meta.as_mut())
                {
                    let mut idx = hd_meta.next_receive_index;
                    loop {
                        if idx > MAX_UNHARDENED_HD_INDEX {
                            return Err(WalletError::InvalidData(
                                "HD key derivation index exhausted",
                            ));
                        }
                        let (secret, used_idx) =
                            hd_seed.derive_transparent_key(false, idx).map_err(|_| {
                                WalletError::InvalidData("HD transparent key derivation failed")
                            })?;
                        idx = used_idx
                            .checked_add(1)
                            .filter(|&v| v <= MAX_UNHARDENED_HD_INDEX)
                            .ok_or(WalletError::InvalidData(
                                "HD key derivation index exhausted",
                            ))?;
                        let k = WalletKey::from_secret(*secret, true)?;
                        if existing.insert(k.key_hash) {
                            hd_meta.next_receive_index = idx;
                            break k;
                        }
                    }
                } else {
                    generate_unique_key_with_set(true, &mut existing)?
                };
                staged_keypool.push_back(KeyPoolEntry {
                    key,
                    created_at: current_unix_seconds(),
                });
            }
        }

        self.hd_meta = staged_hd_meta;
        self.hd_seed = staged_hd_seed;
        self.retired_hd_seeds = staged_retired;
        self.retired_hd_fingerprints = staged_retired_fps;
        self.keypool = staged_keypool;
        self.sapling_keys = staged_sapling_keys;
        self.imported_key_hashes = staged_imported;
        self.sidecars_sealed = true;

        let commit_res = (|| -> Result<(WalletEncryptedSecrets, [u8; 32]), WalletError> {
            let secrets = self.encode_secrets_blob(true)?;

            let (kdf, kek) = new_wallet_kdf(passphrase)?;
            let dek = crate::crypto_rng::random_array::<32>()
                .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
            let wrapped_dek = wrap_wallet_dek(self.network, &kek, &dek)?;
            let mut nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
            crate::crypto_rng::fill_os_random(&mut nonce)
                .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
            let ciphertext = encrypt_wallet_secrets(self.network, &dek, &nonce, &secrets)?;
            let mac = self.compute_security_index_mac(&dek, &nonce, &ciphertext);
            let new_encrypted = WalletEncryptedSecrets {
                kdf,
                wrapped_dek: Some(wrapped_dek),
                nonce,
                ciphertext,
            };

            let pq_rotation = rotated_hd_info
                .as_ref()
                .map(|(old_fp, pq_seed, _, new_fp)| {
                    (old_fp.as_deref(), &**pq_seed, new_fp.as_str())
                });
            let ssp_rotation = rotated_hd_info
                .as_ref()
                .map(|(old_fp, _, ssp_seed, new_fp)| {
                    (old_fp.as_deref(), &**ssp_seed, new_fp.as_str())
                });

            let mut staged_files: Vec<StagedPrivateFile> = Vec::new();
            if let Some(staged_pq) = crate::pq_vault::stage_encrypt_pq_vault_unlocked(
                &data_dir,
                self.network,
                &dek,
                pq_rotation,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to encrypt pq vault: {err}"
                )))
            })? {
                staged_files.push(staged_pq);
            }
            let staged_pq_backups = crate::pq_vault::stage_encrypt_pq_vault_backups_unlocked(
                &data_dir,
                self.network,
                &dek,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to encrypt pq vault backups: {err}"
                )))
            })?;
            staged_files.extend(staged_pq_backups);
            if let Some(staged_pq_timelock) =
                crate::pq_timelock::stage_encrypt_pq_timelock_unlocked(
                    &data_dir,
                    self.network,
                    &dek,
                )
                .map_err(|err| {
                    WalletError::Io(std::io::Error::other(format!(
                        "failed to encrypt pq timelock vaults: {err}"
                    )))
                })?
            {
                staged_files.push(staged_pq_timelock);
            }
            if let Some(staged_ssp) = crate::ssp::stage_encrypt_ssp_vault_unlocked(
                &data_dir,
                self.network,
                &dek,
                ssp_rotation,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to encrypt ssp vault: {err}"
                )))
            })? {
                staged_files.push(staged_ssp);
            }
            let rotated_old_hd_fp = rotated_hd_info
                .as_ref()
                .and_then(|(old_fp, _, _, _)| old_fp.as_deref());
            if let Some(staged_fn) = crate::fluxnode_manager::stage_encrypt_fluxnode_store_unlocked(
                &data_dir,
                self.network,
                &dek,
                rotated_old_hd_fp,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to encrypt managed fluxnodes store: {err}"
                )))
            })? {
                staged_files.push(staged_fn);
            }

            let wallet_bytes = self.encode_wallet_file_bytes(
                Some(&new_encrypted),
                Some(new_encrypted.nonce),
                &new_encrypted.ciphertext,
                Some(mac),
            )?;
            let staged_wallet = StagedPrivateFile::stage(&self.path, &wallet_bytes)?;
            staged_files.push(staged_wallet);

            commit_staged_files_with_journal(&data_dir, staged_files)?;
            Ok((new_encrypted, mac))
        })();

        let (new_encrypted, mac) = match commit_res {
            Ok(res) => res,
            Err(err) => {
                self.hd_meta = prev_hd_meta;
                self.hd_seed = prev_hd_seed;
                self.retired_hd_seeds = prev_retired;
                self.retired_hd_fingerprints = prev_retired_fps;
                self.keypool = prev_keypool;
                self.sapling_keys = prev_sapling_keys;
                self.imported_key_hashes = prev_imported;
                self.sidecars_sealed = prev_sidecars_sealed;
                self.header_mac = prev_header_mac;
                return Err(err);
            }
        };

        self.encrypted_secrets = Some(new_encrypted);
        self.header_mac = Some(mac);
        self.integrity_alert = None;
        self.orphaned_transparent_keys.clear();
        self.orphaned_sapling_keys.clear();
        self.refresh_covered_keys_from_memory();
        self.lock_inner();

        // N5: Warn if any unencrypted pre-restore wallet backups remain in `<data_dir>/backups/`.
        let unencrypted_pre_restore = self.find_unencrypted_pre_restore_backups();
        if !unencrypted_pre_restore.is_empty() {
            log_warn!(
                "Wallet encrypted, but {} unencrypted pre-restore backup(s) remain in {}: {:?}. Remove or move them offline if no longer needed.",
                unencrypted_pre_restore.len(),
                data_dir.join("backups").display(),
                unencrypted_pre_restore
            );
        }
        Ok(())
    }

    /// Lists filenames of any unencrypted `wallet-pre-restore-*.dat` or sidecar
    /// (`pre-restore-*-pq_vault.json`, `pre-restore-*-pq_timelock_vaults.json`,
    /// `pre-restore-*-ssp_vault.json`) backups in `<data_dir>/backups/`.
    pub fn find_unencrypted_pre_restore_backups(&self) -> Vec<String> {
        let backups_dir = self.data_dir().join("backups");
        let Ok(entries) = fs::read_dir(&backups_dir) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let is_wallet_backup = (name.starts_with("wallet-pre-restore-")
                || name.starts_with("wallet-pre-hd-upgrade-"))
                && name.ends_with(".dat");
            let is_sidecar_backup =
                name.starts_with("pre-restore-") || name.starts_with("pre-hd-upgrade-");
            if is_wallet_backup {
                // Read only the 14-byte wallet header (4B version + 1B network + 8B pay_tx_fee +
                // 1B encrypted_flag) so plaintext wallet secrets are never copied into heap memory.
                if let Ok(mut file) = fs::File::open(&path) {
                    let mut header = [0u8; 14];
                    if file.read_exact(&mut header).is_ok() && header[13] == 0 {
                        found.push(name);
                    }
                }
            } else if is_sidecar_backup && name.ends_with("-pq_vault.json") {
                if let Ok(Some(store)) = crate::pq_vault::PqVaultStore::load_from_path(&path) {
                    if store.has_unsealed_secrets() {
                        found.push(name);
                    }
                }
            } else if is_sidecar_backup && name.ends_with("-pq_timelock_vaults.json") {
                if let Ok(Some(store)) =
                    crate::pq_timelock::PqTimelockVaultStore::load_from_path(&path)
                {
                    if store.has_unsealed_secrets() {
                        found.push(name);
                    }
                }
            } else if is_sidecar_backup && name.ends_with("-ssp_vault.json") {
                if let Ok(Some(state)) = crate::ssp::SspVaultState::load_from_path(&path) {
                    if state.has_unsealed_secrets() {
                        found.push(name);
                    }
                }
            } else if is_sidecar_backup && name.ends_with("-fluxnodes.json") {
                if let Ok(Some(store)) =
                    crate::fluxnode_manager::FluxnodeManagerStore::load_from_path(&path)
                {
                    if store.has_unsealed_secrets() {
                        found.push(name);
                    }
                }
            }
        }
        found.sort();
        found
    }

    pub fn walletpassphrase(
        &mut self,
        passphrase: &str,
        timeout: u64,
    ) -> Result<(u64, u64), WalletError> {
        if !self.is_encrypted() {
            return Err(WalletError::WalletNotEncrypted);
        }
        self.lock_if_expired();
        let encrypted = self
            .encrypted_secrets
            .as_ref()
            .ok_or(WalletError::WalletNotEncrypted)?;
        let kek = derive_wallet_key(passphrase, &encrypted.kdf)?;
        let dek = match encrypted.wrapped_dek.as_ref() {
            Some(wrapped) => unwrap_wallet_dek(self.network, &kek, wrapped)?,
            None => Zeroizing::new(*kek),
        };
        if let Some(expected_mac) = self.header_mac {
            let actual_mac =
                self.compute_security_index_mac(&dek, &encrypted.nonce, &encrypted.ciphertext);
            if !ct_eq_32(&actual_mac, &expected_mac) {
                let alert = "wallet.dat security index failed integrity MAC check; possible tampering or corruption".to_string();
                log_error!("{alert}");
                self.integrity_alert = Some(alert);
                return Err(WalletError::InvalidData(
                    "wallet.dat security index failed integrity MAC check; possible tampering or corruption",
                ));
            }
        }
        let plaintext = Zeroizing::new(decrypt_wallet_secrets(
            self.network,
            &dek,
            &encrypted.nonce,
            &encrypted.ciphertext,
        )?);
        self.apply_secrets_blob(&plaintext)?;
        drop(plaintext);

        let unlocked_until = if timeout == 0 {
            WALLET_UNLOCK_NO_TIMEOUT
        } else {
            current_unix_seconds().saturating_add(timeout)
        };
        self.unlocked_until = unlocked_until;
        self.unlock_generation = self.unlock_generation.saturating_add(1);
        self.integrity_alert = None;
        if let Some(existing) = self.unlocked_key.as_mut() {
            existing.zeroize();
        }
        self.unlocked_key = Some(*dek);

        // H1 + M2: On first unlock of a pre-0.2.0 encrypted wallet (missing v17 header MAC or
        // `sidecars_sealed`), seal/authenticate any existing sidecars and persist v17 MAC +
        // `sidecars_sealed = true` atomically via the journal. On already-sealed wallets (M7),
        // immediately verify live sidecars and raise `integrity_alert` if downgraded or tampered.
        if self.header_mac.is_none() || !self.sidecars_sealed {
            self.upgrade_legacy_wallet_and_sidecars_on_unlock(&dek);
        } else {
            self.verify_sealed_sidecars_on_unlock(&dek);
        }

        Ok((unlocked_until, self.unlock_generation))
    }

    fn upgrade_legacy_wallet_and_sidecars_on_unlock(&mut self, dek: &[u8; 32]) {
        let data_dir = self.data_dir();
        let prev_sidecars_sealed = self.sidecars_sealed;
        let prev_encrypted = self.encrypted_secrets.clone();
        let prev_mac = self.header_mac;
        self.sidecars_sealed = true;

        let res = (|| -> Result<(WalletEncryptedSecrets, [u8; 32]), WalletError> {
            let mut staged_files: Vec<StagedPrivateFile> = Vec::new();
            if let Some(staged_pq) = crate::pq_vault::stage_reencrypt_pq_vault_unlocked(
                &data_dir,
                self.network,
                dek,
                dek,
                false,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to upgrade pq vault sidecar: {err}"
                )))
            })? {
                staged_files.push(staged_pq);
            }
            let staged_pq_backups = crate::pq_vault::stage_reencrypt_pq_vault_backups_unlocked(
                &data_dir,
                self.network,
                dek,
                dek,
                false,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to upgrade pq vault backups: {err}"
                )))
            })?;
            staged_files.extend(staged_pq_backups);
            if let Some(staged_tl) = crate::pq_timelock::stage_reencrypt_pq_timelock_unlocked(
                &data_dir,
                self.network,
                dek,
                dek,
                false,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to upgrade pq timelock sidecar: {err}"
                )))
            })? {
                staged_files.push(staged_tl);
            }
            if let Some(staged_ssp) = crate::ssp::stage_reencrypt_ssp_vault_unlocked(
                &data_dir,
                self.network,
                dek,
                dek,
                false,
            )
            .map_err(|err| {
                WalletError::Io(std::io::Error::other(format!(
                    "failed to upgrade ssp vault sidecar: {err}"
                )))
            })? {
                staged_files.push(staged_ssp);
            }
            if let Some(staged_fn) =
                crate::fluxnode_manager::stage_reencrypt_fluxnode_store_unlocked(
                    &data_dir,
                    self.network,
                    dek,
                    dek,
                    false,
                )
                .map_err(|err| {
                    WalletError::Io(std::io::Error::other(format!(
                        "failed to upgrade managed fluxnodes sidecar: {err}"
                    )))
                })?
            {
                staged_files.push(staged_fn);
            }

            let enc_base = self
                .encrypted_secrets
                .as_ref()
                .ok_or(WalletError::WalletNotEncrypted)?;
            let secrets = self.encode_secrets_blob(true)?;
            let mut nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
            crate::crypto_rng::fill_os_random(&mut nonce)
                .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
            let ciphertext = encrypt_wallet_secrets(self.network, dek, &nonce, &secrets)?;
            drop(secrets);
            let mac = self.compute_security_index_mac(dek, &nonce, &ciphertext);
            let updated_enc = WalletEncryptedSecrets {
                kdf: enc_base.kdf.clone(),
                wrapped_dek: enc_base.wrapped_dek.clone(),
                nonce,
                ciphertext,
            };
            let wallet_bytes = self.encode_wallet_file_bytes(
                Some(&updated_enc),
                Some(updated_enc.nonce),
                &updated_enc.ciphertext,
                Some(mac),
            )?;
            staged_files.push(StagedPrivateFile::stage(&self.path, &wallet_bytes)?);
            commit_staged_files_with_journal(&data_dir, staged_files)?;
            Ok((updated_enc, mac))
        })();

        match res {
            Ok((updated_enc, mac)) => {
                self.encrypted_secrets = Some(updated_enc);
                self.header_mac = Some(mac);
                self.refresh_covered_keys_from_memory();
                log_info!(
                    "Upgraded legacy encrypted wallet to v17 security-index MAC and sealed sidecar protection"
                );
            }
            Err(err) => {
                self.sidecars_sealed = prev_sidecars_sealed;
                self.encrypted_secrets = prev_encrypted;
                self.header_mac = prev_mac;
                log_warn!(
                    "Unlocked legacy encrypted wallet, but could not complete one-time v17 sidecar upgrade: {err}"
                );
                if self.header_mac.is_none() {
                    if let Err(save_err) = self.save() {
                        log_warn!(
                            "Could not persist v17 wallet.dat integrity MAC during legacy unlock: {save_err}"
                        );
                    }
                }
            }
        }
    }

    fn verify_sealed_sidecars_on_unlock(&mut self, dek: &[u8; 32]) {
        let data_dir = self.data_dir();
        let mut alerts: Vec<String> = Vec::new();
        if let Err(err) =
            crate::pq_vault::verify_sealed_pq_vault_with_key(&data_dir, self.network, dek)
        {
            log_error!("SECURITY ALERT: {err}");
            alerts.push(err);
        }
        if let Ok(baks) = crate::pq_vault::pq_vault_backup_paths(&data_dir) {
            for bak in baks {
                if let Ok(Some(pq)) = crate::pq_vault::PqVaultStore::load_from_path(&bak) {
                    if pq.has_unsealed_secrets() {
                        log_error!(
                            "SECURITY ALERT: {} contains unsealed plaintext secrets while wallet sidecars are sealed; refusing to auto-seal possible downgrade",
                            bak.display()
                        );
                    }
                }
            }
        }
        if let Err(err) = crate::ssp::verify_sealed_ssp_vault_with_key(&data_dir, self.network, dek)
        {
            log_error!("SECURITY ALERT: {err}");
            alerts.push(err);
        }
        if let Err(err) =
            crate::pq_timelock::verify_sealed_pq_timelock_with_key(&data_dir, self.network, dek)
        {
            log_error!("SECURITY ALERT: {err}");
            alerts.push(err);
        }
        if let Err(err) = crate::fluxnode_manager::verify_sealed_fluxnode_store_with_key(
            &data_dir,
            self.network,
            dek,
        ) {
            log_error!("SECURITY ALERT: {err}");
            alerts.push(err);
        }
        if !alerts.is_empty() {
            self.integrity_alert = Some(alerts.join("; "));
        }
    }

    pub fn walletpassphrasechange(
        &mut self,
        old_passphrase: &str,
        new_passphrase: &str,
    ) -> Result<(), WalletError> {
        self.walletpassphrasechange_with_rekey(old_passphrase, new_passphrase, false)
    }

    /// Changes the wallet passphrase. When `rotate_dek` is `false` (default on v2 wallets),
    /// atomically re-wraps the existing master DEK inside `wallet.dat`. When `rotate_dek` is
    /// `true` (or upgrading a legacy v1 wallet), generates a fresh 256-bit DEK and atomically
    /// re-encrypts `wallet.dat`, all sidecars, and backups via the recovery journal so older
    /// leaked backups cannot decrypt current secrets.
    pub fn walletpassphrasechange_with_rekey(
        &mut self,
        old_passphrase: &str,
        new_passphrase: &str,
        rotate_dek: bool,
    ) -> Result<(), WalletError> {
        if !self.is_encrypted() {
            return Err(WalletError::WalletNotEncrypted);
        }
        // M1: Never re-MAC or re-encrypt a wallet with an active integrity alert.
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to change passphrase while wallet integrity alert is active",
            ));
        }
        validate_new_wallet_passphrase(new_passphrase)?;
        self.lock_if_expired();
        let prev = self
            .encrypted_secrets
            .clone()
            .ok_or(WalletError::WalletNotEncrypted)?;
        let old_kek = derive_wallet_key(old_passphrase, &prev.kdf)?;

        // Fast, single-file crash-atomic path for v2 wrapped-DEK wallets when full DEK rotation
        // is not requested: re-wrap the existing master DEK under the new Argon2 KEK inside
        // wallet.dat without touching any sidecar files or backups.
        if !rotate_dek {
            if let Some(prev_wrapped) = prev.wrapped_dek.as_ref() {
                let dek = unwrap_wallet_dek(self.network, &old_kek, prev_wrapped)?;
                if let Some(expected_mac) = self.header_mac {
                    let actual_mac =
                        self.compute_security_index_mac(&dek, &prev.nonce, &prev.ciphertext);
                    if !ct_eq_32(&actual_mac, &expected_mac) {
                        let alert = "wallet.dat security index failed integrity MAC check; possible tampering or corruption".to_string();
                        log_error!("{alert}");
                        self.integrity_alert = Some(alert);
                        return Err(WalletError::InvalidData(
                            "wallet.dat security index failed integrity MAC check; possible tampering or corruption",
                        ));
                    }
                }
                let verified = Zeroizing::new(decrypt_wallet_secrets(
                    self.network,
                    &dek,
                    &prev.nonce,
                    &prev.ciphertext,
                )?);
                // M1: Verify AEAD-authenticated blob flags & HD identity BEFORE writing any MAC.
                let blob_meta = inspect_secrets_blob_metadata(&verified)?;
                self.verify_blob_metadata_against_public_index(&blob_meta)?;
                drop(verified);

                let (new_kdf, new_kek) = new_wallet_kdf(new_passphrase)?;
                let new_wrapped = wrap_wallet_dek(self.network, &new_kek, &dek)?;
                let new_mac = self
                    .header_mac
                    .map(|_| self.compute_security_index_mac(&dek, &prev.nonce, &prev.ciphertext));
                let new_encrypted = WalletEncryptedSecrets {
                    kdf: new_kdf,
                    wrapped_dek: Some(new_wrapped),
                    nonce: prev.nonce,
                    ciphertext: prev.ciphertext.clone(),
                };
                let wallet_bytes = self.encode_wallet_file_bytes(
                    Some(&new_encrypted),
                    Some(new_encrypted.nonce),
                    &new_encrypted.ciphertext,
                    new_mac,
                )?;
                write_file_atomic(&self.path, &wallet_bytes)?;
                self.encrypted_secrets = Some(new_encrypted);
                self.header_mac = new_mac;
                return Ok(());
            }
        }

        // Full DEK rotation / Legacy v1 -> v2 upgrade path: generate a fresh random master DEK,
        // re-encrypt wallet secrets and all sidecars (including pq_vault.json.bak.*), wrap the DEK
        // under the new Argon2 KEK, and commit atomically via the recovery journal.
        let old_key = match prev.wrapped_dek.as_ref() {
            Some(prev_wrapped) => unwrap_wallet_dek(self.network, &old_kek, prev_wrapped)?,
            None => old_kek,
        };
        if let Some(expected_mac) = self.header_mac {
            let actual_mac =
                self.compute_security_index_mac(&old_key, &prev.nonce, &prev.ciphertext);
            if !ct_eq_32(&actual_mac, &expected_mac) {
                let alert = "wallet.dat security index failed integrity MAC check; possible tampering or corruption".to_string();
                log_error!("{alert}");
                self.integrity_alert = Some(alert);
                return Err(WalletError::InvalidData(
                    "wallet.dat security index failed integrity MAC check; possible tampering or corruption",
                ));
            }
        }
        let plaintext = Zeroizing::new(decrypt_wallet_secrets(
            self.network,
            &old_key,
            &prev.nonce,
            &prev.ciphertext,
        )?);
        // M1: Verify AEAD-authenticated blob flags & HD identity BEFORE re-encrypting or re-MACing.
        let blob_meta = inspect_secrets_blob_metadata(&plaintext)?;
        self.verify_blob_metadata_against_public_index(&blob_meta)?;
        let require_sealed = blob_meta.sidecars_sealed;

        // M2: Upgrade secrets blob flags to require_header_mac | sidecars_sealed on full rekey.
        let upgraded_plaintext = upgrade_secrets_blob_flags(&plaintext, 0x03)?;
        drop(plaintext);

        let (new_kdf, new_kek) = new_wallet_kdf(new_passphrase)?;
        let new_dek = crate::crypto_rng::random_array::<32>()
            .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
        let new_wrapped = wrap_wallet_dek(self.network, &new_kek, &new_dek)?;
        let mut new_nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
        crate::crypto_rng::fill_os_random(&mut new_nonce)
            .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
        let new_ciphertext =
            encrypt_wallet_secrets(self.network, &new_dek, &new_nonce, &upgraded_plaintext)?;
        drop(upgraded_plaintext);
        let new_mac = self.compute_security_index_mac(&new_dek, &new_nonce, &new_ciphertext);
        let new_encrypted = WalletEncryptedSecrets {
            kdf: new_kdf,
            wrapped_dek: Some(new_wrapped),
            nonce: new_nonce,
            ciphertext: new_ciphertext,
        };

        let data_dir = self.data_dir();
        let mut staged_files: Vec<StagedPrivateFile> = Vec::new();
        if let Some(staged_pq) = crate::pq_vault::stage_reencrypt_pq_vault_unlocked(
            &data_dir,
            self.network,
            &old_key,
            &new_dek,
            require_sealed,
        )
        .map_err(|err| {
            if require_sealed {
                self.integrity_alert = Some(format!("pq_vault.json rekey check failed: {err}"));
            }
            WalletError::Io(std::io::Error::other(format!(
                "failed to re-encrypt pq vault: {err}"
            )))
        })? {
            staged_files.push(staged_pq);
        }
        let staged_pq_backups = crate::pq_vault::stage_reencrypt_pq_vault_backups_unlocked(
            &data_dir,
            self.network,
            &old_key,
            &new_dek,
            require_sealed,
        )
        .map_err(|err| {
            WalletError::Io(std::io::Error::other(format!(
                "failed to re-encrypt pq vault backups: {err}"
            )))
        })?;
        staged_files.extend(staged_pq_backups);
        if let Some(staged_pq_timelock) = crate::pq_timelock::stage_reencrypt_pq_timelock_unlocked(
            &data_dir,
            self.network,
            &old_key,
            &new_dek,
            require_sealed,
        )
        .map_err(|err| {
            if require_sealed {
                self.integrity_alert =
                    Some(format!("pq_timelock_vaults.json rekey check failed: {err}"));
            }
            WalletError::Io(std::io::Error::other(format!(
                "failed to re-encrypt pq timelock vaults: {err}"
            )))
        })? {
            staged_files.push(staged_pq_timelock);
        }
        if let Some(staged_ssp) = crate::ssp::stage_reencrypt_ssp_vault_unlocked(
            &data_dir,
            self.network,
            &old_key,
            &new_dek,
            require_sealed,
        )
        .map_err(|err| {
            if require_sealed {
                self.integrity_alert = Some(format!("ssp_vault.json rekey check failed: {err}"));
            }
            WalletError::Io(std::io::Error::other(format!(
                "failed to re-encrypt ssp vault: {err}"
            )))
        })? {
            staged_files.push(staged_ssp);
        }
        if let Some(staged_fn) = crate::fluxnode_manager::stage_reencrypt_fluxnode_store_unlocked(
            &data_dir,
            self.network,
            &old_key,
            &new_dek,
            require_sealed,
        )
        .map_err(|err| {
            if require_sealed {
                self.integrity_alert = Some(format!("fluxnodes.json rekey check failed: {err}"));
            }
            WalletError::Io(std::io::Error::other(format!(
                "failed to re-encrypt managed fluxnodes store: {err}"
            )))
        })? {
            staged_files.push(staged_fn);
        }

        let wallet_bytes = self.encode_wallet_file_bytes(
            Some(&new_encrypted),
            Some(new_encrypted.nonce),
            &new_encrypted.ciphertext,
            Some(new_mac),
        )?;
        let staged_wallet = StagedPrivateFile::stage(&self.path, &wallet_bytes)?;
        staged_files.push(staged_wallet);

        commit_staged_files_with_journal(&data_dir, staged_files)?;

        self.encrypted_secrets = Some(new_encrypted);
        self.header_mac = Some(new_mac);
        self.sidecars_sealed = true;
        if self.unlocked_key.is_some() {
            if let Some(key) = self.unlocked_key.as_mut() {
                key.zeroize();
            }
            self.unlocked_key = Some(*new_dek);
        }
        Ok(())
    }

    fn verify_blob_metadata_against_public_index(
        &mut self,
        meta: &SecretsBlobMeta,
    ) -> Result<(), WalletError> {
        if meta.require_header_mac && self.is_encrypted() && self.header_mac.is_none() {
            let alert =
                "wallet.dat integrity MAC missing or file version downgraded; refusing operation"
                    .to_string();
            log_error!("{alert}");
            self.integrity_alert = Some(alert);
            return Err(WalletError::InvalidData(
                "wallet.dat integrity MAC missing or file version downgraded",
            ));
        }
        if let (Some((scheme_id, fp)), Some(pub_meta)) =
            (meta.hd_seed_identity, self.hd_meta.as_ref())
        {
            if scheme_id != pub_meta.scheme_id || fp != pub_meta.fingerprint {
                let alert =
                    "wallet.dat HD metadata does not match encrypted master seed".to_string();
                log_error!("{alert}");
                self.integrity_alert = Some(alert);
                return Err(WalletError::InvalidData(
                    "wallet.dat HD metadata does not match encrypted master seed",
                ));
            }
        }
        if !meta.issued_transparent_hashes.is_empty()
            && self
                .keypool
                .iter()
                .any(|entry| meta.issued_transparent_hashes.contains(&entry.key.key_hash))
        {
            let alert =
                "wallet.dat keypool contains an already-issued key; possible tampering or address-reuse downgrade"
                    .to_string();
            log_error!("{alert}");
            self.integrity_alert = Some(alert);
            return Err(WalletError::InvalidData(
                "wallet.dat keypool contains an already-issued key",
            ));
        }
        Ok(())
    }

    pub fn set_pay_tx_fee_per_kb(&mut self, fee: i64) -> Result<(), WalletError> {
        self.lock_if_expired();
        let prev = self.pay_tx_fee_per_kb;
        self.pay_tx_fee_per_kb = fee;
        if let Err(err) = self.save() {
            self.pay_tx_fee_per_kb = prev;
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub fn key_count(&self) -> usize {
        self.keys.len()
    }

    pub fn keypool_size(&self) -> usize {
        self.keypool.len()
    }

    #[cfg(test)]
    pub fn sapling_key_count(&self) -> usize {
        self.sapling_keys.len()
    }

    #[cfg(test)]
    pub fn sapling_viewing_key_count(&self) -> usize {
        self.sapling_viewing_keys.len()
    }

    pub(crate) fn has_sapling_keys(&self) -> bool {
        !self.sapling_keys.is_empty() || !self.sapling_viewing_keys.is_empty()
    }

    pub fn keypool_oldest(&self) -> u64 {
        self.keypool
            .front()
            .map(|entry| entry.created_at)
            .unwrap_or(0)
    }

    pub fn tx_count(&self) -> usize {
        self.tx_history.len()
    }

    pub fn recent_transactions(&self, limit: usize) -> Vec<(Hash256, u64)> {
        let mut items: Vec<(Hash256, u64)> = self
            .tx_received_at
            .iter()
            .map(|(txid, received_at)| (*txid, *received_at))
            .collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        items.truncate(limit);
        items
    }

    pub fn sapling_scan_height(&self) -> i32 {
        self.sapling_scan_height
    }

    pub fn sapling_note_count(&self) -> usize {
        self.sapling_notes.len()
    }

    pub fn tx_received_time(&self, txid: &Hash256) -> Option<u64> {
        self.tx_received_at.get(txid).copied()
    }

    pub fn transaction_bytes(&self, txid: &Hash256) -> Option<&[u8]> {
        self.tx_store.get(txid).map(|bytes| bytes.as_slice())
    }

    pub fn transaction_values(&self, txid: &Hash256) -> Option<&BTreeMap<String, String>> {
        self.tx_values.get(txid)
    }

    pub fn stored_transactions(&self) -> Vec<(Hash256, u64)> {
        self.tx_store
            .keys()
            .map(|txid| (*txid, self.tx_received_at.get(txid).copied().unwrap_or(0)))
            .collect()
    }

    pub fn record_txids(
        &mut self,
        txids: impl IntoIterator<Item = Hash256>,
    ) -> Result<usize, WalletError> {
        self.lock_if_expired();
        let now = current_unix_seconds();
        let prev_len = self.tx_history.len();
        for txid in txids {
            if self.tx_history.insert(txid) {
                self.tx_received_at.entry(txid).or_insert(now);
            }
        }
        let added = self.tx_history.len().saturating_sub(prev_len);
        if added > 0 {
            self.save()?;
            self.revision = self.revision.saturating_add(1);
        }
        Ok(added)
    }

    pub fn record_transactions(
        &mut self,
        transactions: impl IntoIterator<Item = (Hash256, Vec<u8>)>,
    ) -> Result<usize, WalletError> {
        self.lock_if_expired();
        let now = current_unix_seconds();
        let prev_len = self.tx_history.len();
        let mut changed = false;

        for (txid, raw) in transactions {
            if self.tx_history.insert(txid) {
                self.tx_received_at.entry(txid).or_insert(now);
                changed = true;
            }
            match self.tx_store.get(&txid) {
                Some(existing) if existing.as_slice() == raw.as_slice() => {}
                _ => {
                    self.tx_store.insert(txid, raw);
                    changed = true;
                }
            }
        }

        let added = self.tx_history.len().saturating_sub(prev_len);
        if changed {
            self.save()?;
            self.revision = self.revision.saturating_add(1);
        }
        Ok(added)
    }

    pub fn record_transaction_with_values(
        &mut self,
        txid: Hash256,
        raw: Vec<u8>,
        values: BTreeMap<String, String>,
    ) -> Result<(), WalletError> {
        self.lock_if_expired();
        let now = current_unix_seconds();
        let mut changed = false;

        if self.tx_history.insert(txid) {
            self.tx_received_at.entry(txid).or_insert(now);
            changed = true;
        }
        match self.tx_store.get(&txid) {
            Some(existing) if existing.as_slice() == raw.as_slice() => {}
            _ => {
                self.tx_store.insert(txid, raw);
                changed = true;
            }
        }

        if !values.is_empty() {
            let entry = self.tx_values.entry(txid).or_default();
            for (key, value) in values {
                if value.is_empty() {
                    continue;
                }
                match entry.get(&key) {
                    Some(existing) if existing == &value => {}
                    _ => {
                        entry.insert(key, value);
                        changed = true;
                    }
                }
            }
            if entry.is_empty() {
                self.tx_values.remove(&txid);
            }
        }

        if changed {
            self.save()?;
            self.revision = self.revision.saturating_add(1);
        }
        Ok(())
    }

    pub fn coin_control(&self) -> &CoinControlStore {
        &self.coin_control
    }

    pub fn auto_lock_collaterals(&self) -> bool {
        self.coin_control.auto_lock_collaterals
    }

    fn save_coin_control(&self) -> Result<(), WalletError> {
        let data_dir = self.data_dir();
        self.coin_control.save(&data_dir).map_err(WalletError::Io)
    }

    pub fn set_auto_lock_collaterals(&mut self, enabled: bool) -> Result<(), WalletError> {
        let prev = self.coin_control.clone();
        self.coin_control.auto_lock_collaterals = enabled;
        if let Err(err) = self.save_coin_control() {
            self.coin_control = prev;
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub fn lock_outpoint_with_reason(
        &mut self,
        outpoint: OutPoint,
        reason: impl Into<String>,
    ) -> Result<(), WalletError> {
        let prev = self.coin_control.clone();
        if self.coin_control.lock_outpoint(&outpoint, reason) {
            if let Err(err) = self.save_coin_control() {
                self.coin_control = prev;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
        }
        Ok(())
    }

    pub fn lock_outpoints_with_reason(
        &mut self,
        outpoints: impl IntoIterator<Item = OutPoint>,
        reason: impl Into<String>,
    ) -> Result<(), WalletError> {
        let reason = reason.into();
        let prev = self.coin_control.clone();
        let mut changed = false;
        for outpoint in outpoints {
            if self.coin_control.lock_outpoint(&outpoint, reason.clone()) {
                changed = true;
            }
        }
        if changed {
            if let Err(err) = self.save_coin_control() {
                self.coin_control = prev;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
        }
        Ok(())
    }

    pub fn relock_collateral_outpoint(&mut self, outpoint: &OutPoint) -> Result<(), WalletError> {
        let prev = self.coin_control.clone();
        if self.coin_control.relock_collateral(outpoint) {
            if let Err(err) = self.save_coin_control() {
                self.coin_control = prev;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
        }
        Ok(())
    }

    pub fn unlock_outpoints_with_overrides(
        &mut self,
        outpoints: impl IntoIterator<Item = (OutPoint, bool)>,
    ) -> Result<(), WalletError> {
        let prev = self.coin_control.clone();
        let mut changed = false;
        for (outpoint, record_collateral_override) in outpoints {
            if self
                .coin_control
                .unlock_outpoint(&outpoint, record_collateral_override)
            {
                changed = true;
            }
        }
        if changed {
            if let Err(err) = self.save_coin_control() {
                self.coin_control = prev;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
        }
        Ok(())
    }

    pub fn unlock_all_manual_outpoints(&mut self) -> Result<(), WalletError> {
        let prev = self.coin_control.clone();
        if self.coin_control.unlock_all_manual() {
            if let Err(err) = self.save_coin_control() {
                self.coin_control = prev;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
        }
        Ok(())
    }

    pub fn locked_outpoints(&self) -> Vec<OutPoint> {
        self.coin_control.manual_locked_outpoints()
    }

    pub fn default_address(&self) -> Result<Option<String>, WalletError> {
        let Some(key) = self.keys.first() else {
            return Ok(None);
        };
        Ok(Some(key.address(self.network)?))
    }

    pub(crate) fn transparent_address_infos(
        &self,
    ) -> Result<Vec<TransparentAddressInfo>, WalletError> {
        let mut out = Vec::with_capacity(self.keys.len());
        for key in &self.keys {
            let address = key.address(self.network)?;
            let script_pubkey = key.p2pkh_script_pubkey()?;
            let label = self.address_labels.get(&script_pubkey).cloned();
            let is_change = self.change_key_hashes.contains(&key.key_hash);
            let is_imported =
                self.hd_meta.is_some() && self.imported_key_hashes.contains(&key.key_hash);
            out.push(TransparentAddressInfo {
                address,
                label,
                is_change,
                is_imported,
            });
        }
        Ok(out)
    }

    pub(crate) fn sapling_address_infos(&self) -> Result<Vec<SaplingAddressInfo>, WalletError> {
        let hrp = Hrp::parse(sapling_address_hrp(self.network))
            .map_err(|_| WalletError::InvalidData("invalid sapling address hrp"))?;

        // Map address -> (is_watchonly, is_imported). Spendable entries always take priority over
        // watch-only entries if an address ever appeared in both sets.
        let mut out = BTreeMap::<String, (bool, bool)>::new();
        for (entry_idx, entry) in self.sapling_keys.iter().enumerate() {
            let is_imported = self.hd_meta.is_some() && entry_idx > 0;
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();
            let mut index = DiversifierIndex::from([0u8; 11]);
            let stop = DiversifierIndex::from(entry.next_diversifier_index);
            while index < stop {
                let Some((found_index, address)) = dfvk.find_address(index) else {
                    return Err(WalletError::InvalidData(
                        "sapling diversifier space exhausted",
                    ));
                };
                if found_index >= stop {
                    break;
                }
                let encoded = bech32::encode::<Bech32>(hrp, address.to_bytes().as_slice())
                    .map_err(|_| WalletError::InvalidData("failed to encode sapling address"))?;
                out.insert(encoded, (false, is_imported));
                index = found_index;
                index
                    .increment()
                    .map_err(|_| WalletError::InvalidData("sapling diversifier index overflow"))?;
            }
        }
        for bytes in self.sapling_viewing_addresses_bytes()? {
            let encoded = bech32::encode::<Bech32>(hrp, bytes.as_slice())
                .map_err(|_| WalletError::InvalidData("failed to encode sapling address"))?;
            out.entry(encoded).or_insert((true, false));
        }

        Ok(out
            .into_iter()
            .map(
                |(address, (is_watchonly, is_imported))| SaplingAddressInfo {
                    address,
                    is_watchonly,
                    is_imported,
                },
            )
            .collect())
    }

    pub fn can_spend_script_pubkey(&self, script_pubkey: &[u8]) -> bool {
        if let Some(key_hash) = p2pkh_key_hash_from_script_pubkey(script_pubkey) {
            return self.has_key_hash(&key_hash);
        }
        let Some(script_hash) = p2sh_hash_from_script_pubkey(script_pubkey) else {
            return false;
        };
        let Some(redeem_script) = self.redeem_scripts.get(&script_hash) else {
            return false;
        };
        self.can_spend_redeem_script(redeem_script)
    }

    pub fn all_script_pubkeys(&self) -> Result<Vec<Vec<u8>>, WalletError> {
        let mut out = Vec::with_capacity(self.keys.len() + self.redeem_scripts.len());
        for key in &self.keys {
            out.push(key.p2pkh_script_pubkey()?);
        }
        for redeem_script in self.redeem_scripts.values() {
            if !self.can_spend_redeem_script(redeem_script) {
                continue;
            }
            out.push(p2sh_script_pubkey_from_redeem_script(redeem_script));
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    pub fn all_script_pubkeys_including_watchonly(&self) -> Result<Vec<Vec<u8>>, WalletError> {
        let mut out = self.all_script_pubkeys()?;
        out.extend(self.watch_scripts.iter().cloned());
        for redeem_script in self.redeem_scripts.values() {
            out.push(p2sh_script_pubkey_from_redeem_script(redeem_script));
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    pub fn script_pubkey_is_watchonly(&self, script_pubkey: &[u8]) -> bool {
        if self.can_spend_script_pubkey(script_pubkey) {
            return false;
        }
        if let Some(script_hash) = p2sh_hash_from_script_pubkey(script_pubkey) {
            if self.redeem_scripts.contains_key(&script_hash) {
                return true;
            }
        }
        self.watch_scripts
            .iter()
            .any(|spk| spk.as_slice() == script_pubkey)
    }

    pub fn pubkey_bytes_for_p2pkh_script_pubkey(
        &self,
        script_pubkey: &[u8],
    ) -> Result<Option<Vec<u8>>, WalletError> {
        let Some(key_hash) = p2pkh_key_hash_from_script_pubkey(script_pubkey) else {
            return Ok(None);
        };

        for key in &self.keys {
            if key.key_hash != key_hash {
                continue;
            }
            if !key.pubkey_bytes.is_empty() {
                return Ok(Some(key.pubkey_bytes.clone()));
            }
            if key.secret.is_some() {
                return Ok(Some(key.pubkey_bytes()?));
            }
            return Ok(None);
        }

        for entry in &self.keypool {
            if entry.key.key_hash != key_hash {
                continue;
            }
            if !entry.key.pubkey_bytes.is_empty() {
                return Ok(Some(entry.key.pubkey_bytes.clone()));
            }
            if entry.key.secret.is_some() {
                return Ok(Some(entry.key.pubkey_bytes()?));
            }
            return Ok(None);
        }

        Ok(None)
    }

    pub fn redeem_script_for_p2sh_script_pubkey(&self, script_pubkey: &[u8]) -> Option<Vec<u8>> {
        let script_hash = p2sh_hash_from_script_pubkey(script_pubkey)?;
        self.redeem_scripts.get(&script_hash).cloned()
    }

    /// Returns `true` when `script_pubkey` is a wallet-tracked P2SH multisig script for which
    /// this wallet holds at least one signing key (works even when the wallet is locked).
    pub fn has_multisig_fluxnode_signer(&self, script_pubkey: &[u8]) -> bool {
        let Some(redeem_script) = self.redeem_script_for_p2sh_script_pubkey(script_pubkey) else {
            return false;
        };
        let Some((_required, pubkeys)) = parse_multisig_redeem_script_with_required(&redeem_script)
        else {
            return false;
        };
        pubkeys.iter().any(|pk| self.has_pubkey(pk))
    }

    /// Resolves `(signing_secret_key, compressed_pubkey_bytes, redeem_script)` for a wallet-owned
    /// P2SH multisig `script_pubkey`. Requires unlocked wallet when encrypted.
    pub fn signing_key_and_redeem_script_for_p2sh_multisig(
        &self,
        script_pubkey: &[u8],
    ) -> Result<Option<(SecretKey, Vec<u8>, Vec<u8>)>, WalletError> {
        self.require_unlocked_ref()?;
        let Some(redeem_script) = self.redeem_script_for_p2sh_script_pubkey(script_pubkey) else {
            return Ok(None);
        };
        let Some((_required, pubkeys)) = parse_multisig_redeem_script_with_required(&redeem_script)
        else {
            return Ok(None);
        };
        for pk in pubkeys {
            if let Some(sk) = self.signing_key_for_pubkey(&pk)? {
                return Ok(Some((sk, pk.serialize().to_vec(), redeem_script)));
            }
        }
        Ok(None)
    }

    pub fn signing_key_for_pubkey(
        &self,
        pubkey: &PublicKey,
    ) -> Result<Option<SecretKey>, WalletError> {
        self.require_unlocked_ref()?;
        for key in &self.keys {
            if key.secret.is_none() && self.orphaned_transparent_keys.contains(&key.key_hash) {
                continue;
            }
            let secret = key.secret_key()?;
            let candidate = PublicKey::from_secret_key(secp(), &secret);
            if &candidate == pubkey {
                return Ok(Some(secret));
            }
        }
        for entry in &self.keypool {
            if entry.key.secret.is_none()
                && self.orphaned_transparent_keys.contains(&entry.key.key_hash)
            {
                continue;
            }
            let secret = entry.key.secret_key()?;
            let candidate = PublicKey::from_secret_key(secp(), &secret);
            if &candidate == pubkey {
                return Ok(Some(secret));
            }
        }
        Ok(None)
    }

    pub fn import_wif(&mut self, wif: &str) -> Result<(), WalletError> {
        let _ = self.import_wif_with_details(wif)?;
        Ok(())
    }

    pub fn import_wif_with_details(&mut self, wif: &str) -> Result<ImportedWifResult, WalletError> {
        self.require_unlocked()?;
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to import private key while wallet integrity alert is active",
            ));
        }
        let (mut raw_secret, compressed) = wif_to_secret_key(wif, self.network)
            .map_err(|_| WalletError::InvalidData("invalid wif"))?;
        let secret = Zeroizing::new(raw_secret);
        raw_secret.zeroize();
        let key = WalletKey::from_secret(*secret, compressed)?;
        let imported_hash = key.key_hash;
        let address = key.address(self.network)?;
        let script_pubkey = key.p2pkh_script_pubkey()?;

        if let Some(existing_idx) = self
            .keys
            .iter()
            .position(|existing| existing.key_hash == imported_hash)
        {
            // Already owned with secret material intact: idempotent, never alters HD flags.
            if self.keys[existing_idx].secret.is_some() {
                let prev_watch = self.watch_scripts.clone();
                let removed_watch = self.watch_scripts.iter().any(|s| s == &script_pubkey);
                if removed_watch {
                    self.watch_scripts.retain(|s| s != &script_pubkey);
                    if let Err(err) = self.save() {
                        self.watch_scripts = prev_watch;
                        return Err(err);
                    }
                    self.revision = self.revision.saturating_add(1);
                }
                return Ok(ImportedWifResult {
                    address,
                    script_pubkey,
                    was_new: false,
                    is_imported_standalone: self.imported_key_hashes.contains(&imported_hash),
                });
            }
            // Recover an orphaned transparent key whose secret was missing by restoring it in place.
            let prev_key = self.keys[existing_idx].clone();
            let was_orphaned = self.orphaned_transparent_keys.remove(&imported_hash);
            let added_imported = self.imported_key_hashes.insert(imported_hash);
            let prev_watch = self.watch_scripts.clone();
            self.watch_scripts.retain(|s| s != &script_pubkey);
            self.keys[existing_idx] = key;
            if let Err(err) = self.save() {
                self.keys[existing_idx] = prev_key;
                if was_orphaned {
                    self.orphaned_transparent_keys.insert(imported_hash);
                }
                if added_imported {
                    self.imported_key_hashes.remove(&imported_hash);
                }
                self.watch_scripts = prev_watch;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
            return Ok(ImportedWifResult {
                address,
                script_pubkey,
                was_new: true,
                is_imported_standalone: self.imported_key_hashes.contains(&imported_hash),
            });
        }

        let promoted_from_pool = self
            .keypool
            .iter()
            .position(|entry| entry.key.key_hash == imported_hash)
            .and_then(|pos| self.keypool.remove(pos).map(|entry| (pos, entry)));
        let added_imported =
            promoted_from_pool.is_none() && self.imported_key_hashes.insert(imported_hash);
        let prev_watch = self.watch_scripts.clone();
        self.watch_scripts.retain(|s| s != &script_pubkey);
        let prev_len = self.keys.len();
        self.keys.push(key);
        if let Err(err) = self.save() {
            self.keys.truncate(prev_len);
            if added_imported {
                self.imported_key_hashes.remove(&imported_hash);
            }
            if let Some((pos, entry)) = promoted_from_pool {
                self.keypool.insert(pos.min(self.keypool.len()), entry);
            }
            self.watch_scripts = prev_watch;
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(ImportedWifResult {
            address,
            script_pubkey,
            was_new: true,
            is_imported_standalone: self.imported_key_hashes.contains(&imported_hash),
        })
    }

    pub fn import_watch_script_pubkey(
        &mut self,
        script_pubkey: Vec<u8>,
    ) -> Result<(), WalletError> {
        self.lock_if_expired();
        let owned = self
            .all_script_pubkeys()?
            .iter()
            .any(|spk| spk.as_slice() == script_pubkey.as_slice());
        if owned {
            return Ok(());
        }
        if self
            .watch_scripts
            .iter()
            .any(|spk| spk.as_slice() == script_pubkey.as_slice())
        {
            return Ok(());
        }
        self.watch_scripts.push(script_pubkey);
        if let Err(err) = self.save() {
            self.watch_scripts.pop();
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub fn import_redeem_script(&mut self, redeem_script: Vec<u8>) -> Result<(), WalletError> {
        self.lock_if_expired();
        let hash = hash160(&redeem_script);
        if self
            .redeem_scripts
            .get(&hash)
            .is_some_and(|existing| existing.as_slice() == redeem_script.as_slice())
        {
            return Ok(());
        }

        let prev = self.redeem_scripts.insert(hash, redeem_script);
        if let Err(err) = self.save() {
            match prev {
                Some(existing) => {
                    self.redeem_scripts.insert(hash, existing);
                }
                None => {
                    self.redeem_scripts.remove(&hash);
                }
            }
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub fn dump_wif_for_address(&self, address: &str) -> Result<Option<String>, WalletError> {
        self.require_unlocked_ref()?;
        for key in &self.keys {
            if key.address(self.network)? == address {
                return Ok(Some(key.wif(self.network)?));
            }
        }
        Ok(None)
    }

    pub fn export_wallet_dump(
        &self,
        include_sapling_keys: bool,
    ) -> Result<Zeroizing<String>, WalletError> {
        self.require_unlocked_ref()?;
        #[derive(Clone, Copy)]
        enum TransparentDumpFlag {
            Default,
            Change,
            Reserve,
        }

        struct TransparentDumpEntry {
            address: String,
            wif: Zeroizing<String>,
            flag: TransparentDumpFlag,
            label: String,
        }

        let mut out = Zeroizing::new(String::new());
        out.push_str("# Wallet dump created by fluxd-rust\n");
        out.push_str(&format!("# * Created on {WALLET_DUMP_EPOCH}\n"));
        out.push('\n');

        let mut transparent = Vec::new();
        let mut orphaned_addresses = Vec::new();

        for key in &self.keys {
            let address = key.address(self.network)?;
            if key.secret.is_none() && self.orphaned_transparent_keys.contains(&key.key_hash) {
                orphaned_addresses.push(address);
                continue;
            }
            let wif = Zeroizing::new(key.wif(self.network)?);
            let key_hash = key.p2pkh_key_hash()?;
            let label = if let Ok(script_pubkey) = key.p2pkh_script_pubkey() {
                self.label_for_script_pubkey(&script_pubkey)
                    .unwrap_or("")
                    .to_string()
            } else {
                String::new()
            };
            let flag = if self.change_key_hashes.contains(&key_hash) {
                TransparentDumpFlag::Change
            } else {
                TransparentDumpFlag::Default
            };
            transparent.push(TransparentDumpEntry {
                address,
                wif,
                flag,
                label,
            });
        }

        for entry in &self.keypool {
            let address = entry.key.address(self.network)?;
            if entry.key.secret.is_none()
                && self.orphaned_transparent_keys.contains(&entry.key.key_hash)
            {
                orphaned_addresses.push(address);
                continue;
            }
            let wif = Zeroizing::new(entry.key.wif(self.network)?);
            transparent.push(TransparentDumpEntry {
                address,
                wif,
                flag: TransparentDumpFlag::Reserve,
                label: String::new(),
            });
        }

        transparent.sort_by(|a, b| a.address.cmp(&b.address).then_with(|| a.wif.cmp(&b.wif)));

        for entry in transparent {
            let flag = match entry.flag {
                TransparentDumpFlag::Reserve => "reserve=1".to_string(),
                TransparentDumpFlag::Change => "change=1".to_string(),
                TransparentDumpFlag::Default => {
                    format!("label={}", encode_wallet_dump_string(&entry.label))
                }
            };
            out.push_str(&format!(
                "{} {} {} # addr={}\n",
                entry.wif.as_str(),
                WALLET_DUMP_EPOCH,
                flag,
                entry.address
            ));
        }

        for addr in orphaned_addresses {
            out.push_str(&format!(
                "# WARNING: missing encrypted secret for orphaned address {addr}\n"
            ));
        }

        if include_sapling_keys {
            out.push('\n');
            out.push_str("# Sapling keys\n");
            out.push('\n');

            let addr_hrp = match self.network {
                Network::Mainnet => "za",
                Network::Testnet => "ztestacadia",
                Network::Regtest => "zregtestsapling",
            };
            let addr_hrp = Hrp::parse(addr_hrp)
                .map_err(|_| WalletError::InvalidData("invalid sapling address hrp"))?;

            let sk_hrp = match self.network {
                Network::Mainnet => "secret-extended-key-main",
                Network::Testnet => "secret-extended-key-test",
                Network::Regtest => "secret-extended-key-regtest",
            };
            let sk_hrp = Hrp::parse(sk_hrp)
                .map_err(|_| WalletError::InvalidData("invalid sapling spending key hrp"))?;

            let mut sapling_lines: Vec<(Zeroizing<String>, String)> = Vec::new();
            for entry in &self.sapling_keys {
                if entry.extsk.is_none() && self.orphaned_sapling_keys.contains(&entry.extfvk) {
                    out.push_str(
                        "# WARNING: missing encrypted spending key for orphaned sapling entry\n",
                    );
                    continue;
                }
                let extsk_bytes = entry.extsk.ok_or(WalletError::WalletLocked)?;
                let extsk = ExtendedSpendingKey::from_bytes(&extsk_bytes).map_err(|_| {
                    WalletError::InvalidData("invalid sapling spending key encoding")
                })?;
                let dfvk = extsk.to_diversifiable_full_viewing_key();
                let (_, addr) = dfvk.find_address(DiversifierIndex::from([0u8; 11])).ok_or(
                    WalletError::InvalidData("sapling diversifier space exhausted"),
                )?;
                let addr_bytes = addr.to_bytes();
                let zaddr = bech32::encode::<Bech32>(addr_hrp, addr_bytes.as_slice())
                    .map_err(|_| WalletError::InvalidData("failed to encode sapling address"))?;
                let zkey = Zeroizing::new(
                    bech32::encode::<Bech32>(sk_hrp, extsk_bytes.as_slice()).map_err(|_| {
                        WalletError::InvalidData("failed to encode sapling spending key")
                    })?,
                );
                sapling_lines.push((zkey, zaddr));
            }
            sapling_lines
                .sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()).then_with(|| a.1.cmp(&b.1)));
            sapling_lines.dedup_by(|a, b| a.0.as_str() == b.0.as_str() && a.1 == b.1);

            for (zkey, zaddr) in sapling_lines {
                out.push_str(&format!(
                    "{} {} # zaddr={}\n",
                    zkey.as_str(),
                    WALLET_DUMP_EPOCH,
                    zaddr
                ));
            }

            out.push('\n');
        }

        out.push_str("# End of dump\n");
        Ok(out)
    }

    pub fn generate_new_address(&mut self, compressed: bool) -> Result<String, WalletError> {
        self.reserve_from_keypool_or_generate(compressed, false)
    }

    pub fn generate_new_change_address(&mut self, compressed: bool) -> Result<String, WalletError> {
        self.reserve_from_keypool_or_generate(compressed, true)
    }

    #[cfg(test)]
    pub fn is_change_script_pubkey(&self, script_pubkey: &[u8]) -> bool {
        let Some(key_hash) = extract_p2pkh_hash(script_pubkey) else {
            return false;
        };
        self.change_key_hashes.contains(&key_hash)
    }

    pub fn change_key_hashes(&self) -> Vec<[u8; 20]> {
        self.change_key_hashes.iter().copied().collect()
    }

    pub(crate) fn sapling_note_map(&self) -> &BTreeMap<SaplingNoteKey, SaplingNoteRecord> {
        &self.sapling_notes
    }

    pub(crate) fn sapling_witness_map(
        &self,
    ) -> &BTreeMap<SaplingNoteKey, SaplingIncrementalWitness> {
        &self.sapling_witnesses
    }

    pub(crate) fn backfill_sapling_note_rseed(
        &mut self,
        key: SaplingNoteKey,
        rseed: SaplingRseedBytes,
    ) -> Result<bool, WalletError> {
        self.lock_if_expired();
        let Some(note) = self.sapling_notes.get(&key) else {
            return Ok(false);
        };
        if note.rseed.is_some() {
            return Ok(false);
        }

        if let Some(note) = self.sapling_notes.get_mut(&key) {
            note.rseed = Some(rseed);
        }
        if let Err(err) = self.save() {
            if let Some(note) = self.sapling_notes.get_mut(&key) {
                note.rseed = None;
            }
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(true)
    }

    pub fn reset_sapling_scan(&mut self) -> Result<(), WalletError> {
        self.lock_if_expired();
        let prev_scan_height = self.sapling_scan_height;
        let prev_scan_hash = self.sapling_scan_hash;
        let prev_next_position = self.sapling_next_position;
        let prev_notes = self.sapling_notes.clone();
        let prev_tree = self.sapling_tree.clone();
        let prev_witnesses = self.sapling_witnesses.clone();

        self.sapling_scan_height = -1;
        self.sapling_scan_hash = [0u8; 32];
        self.sapling_next_position = 0;
        self.sapling_notes.clear();
        self.sapling_tree = SaplingCommitmentTree::empty();
        self.sapling_witnesses.clear();

        if let Err(err) = self.save() {
            self.sapling_scan_height = prev_scan_height;
            self.sapling_scan_hash = prev_scan_hash;
            self.sapling_next_position = prev_next_position;
            self.sapling_notes = prev_notes;
            self.sapling_tree = prev_tree;
            self.sapling_witnesses = prev_witnesses;
            return Err(err);
        }

        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub fn ensure_sapling_scan_initialized_to_tip<S: KeyValueStore>(
        &mut self,
        chainstate: &ChainState<S>,
    ) -> Result<(), WalletError> {
        self.lock_if_expired();
        if self.sapling_scan_height >= 0 {
            return Ok(());
        }
        if !self.sapling_notes.is_empty() {
            return Ok(());
        }

        let tip = chainstate
            .best_block()
            .map_err(|err| WalletError::ChainState(err.to_string()))?;
        let Some(tip) = tip else {
            return Ok(());
        };
        let sapling_count = chainstate
            .sapling_commitment_count()
            .map_err(|err| WalletError::ChainState(err.to_string()))?;
        let tree_bytes = chainstate
            .sapling_tree_bytes()
            .map_err(|err| WalletError::ChainState(err.to_string()))?;
        let sapling_tree = read_commitment_tree(Cursor::new(tree_bytes))
            .map_err(|_| WalletError::InvalidData("invalid sapling tree encoding"))?;

        let prev_scan_height = self.sapling_scan_height;
        let prev_scan_hash = self.sapling_scan_hash;
        let prev_next_position = self.sapling_next_position;
        let prev_tree = self.sapling_tree.clone();
        let prev_witnesses = self.sapling_witnesses.clone();

        self.sapling_scan_height = tip.height;
        self.sapling_scan_hash = tip.hash;
        self.sapling_next_position = sapling_count;
        self.sapling_tree = sapling_tree;
        self.sapling_witnesses.clear();

        if let Err(err) = self.save() {
            self.sapling_scan_height = prev_scan_height;
            self.sapling_scan_hash = prev_scan_hash;
            self.sapling_next_position = prev_next_position;
            self.sapling_tree = prev_tree;
            self.sapling_witnesses = prev_witnesses;
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    pub fn sync_sapling_notes<S: KeyValueStore>(
        &mut self,
        chainstate: &ChainState<S>,
    ) -> Result<(), WalletError> {
        self.lock_if_expired();
        if self.sapling_keys.is_empty() && self.sapling_viewing_keys.is_empty() {
            return Ok(());
        }

        let tip = chainstate
            .best_block()
            .map_err(|err| WalletError::ChainState(err.to_string()))?;
        let Some(tip) = tip else {
            return Ok(());
        };

        let prev_scan_height = self.sapling_scan_height;
        let prev_scan_hash = self.sapling_scan_hash;
        let prev_next_position = self.sapling_next_position;
        let prev_notes = self.sapling_notes.clone();
        let prev_tree = self.sapling_tree.clone();
        let prev_witnesses = self.sapling_witnesses.clone();

        if self.sapling_scan_height < 0 {
            self.sapling_scan_hash = [0u8; 32];
            self.sapling_next_position = 0;
            self.sapling_tree = SaplingCommitmentTree::empty();
            self.sapling_witnesses.clear();
        }

        let scan_keys = self.sapling_scan_keys()?;

        let mut needs_full_rescan = false;
        if self.sapling_scan_height >= 0 {
            let tree_size = self.sapling_tree.size() as u64;
            if tree_size != self.sapling_next_position
                || self.sapling_witnesses.len() != self.sapling_notes.len()
            {
                needs_full_rescan = true;
            }
        }

        if self.sapling_scan_height >= 0 && !needs_full_rescan {
            let best_hash = chainstate
                .height_hash(self.sapling_scan_height)
                .map_err(|err| WalletError::ChainState(err.to_string()))?;
            if best_hash != Some(self.sapling_scan_hash) {
                needs_full_rescan = true;
            }
        }

        if needs_full_rescan {
            self.sapling_scan_height = -1;
            self.sapling_scan_hash = [0u8; 32];
            self.sapling_next_position = 0;
            self.sapling_notes.clear();
            self.sapling_tree = SaplingCommitmentTree::empty();
            self.sapling_witnesses.clear();
        }

        let mut height = self.sapling_scan_height.saturating_add(1);
        while height <= tip.height {
            let hash = chainstate
                .height_hash(height)
                .map_err(|err| WalletError::ChainState(err.to_string()))?
                .ok_or(WalletError::InvalidData(
                    "missing block hash for wallet scan",
                ))?;
            let block = read_block_by_hash(chainstate, &hash)?;

            for tx in &block.transactions {
                let txid = tx
                    .txid()
                    .map_err(|_| WalletError::InvalidData("invalid transaction encoding"))?;
                for (out_index, output) in tx.shielded_outputs.iter().enumerate() {
                    let position = self.sapling_next_position;
                    let cmu = Option::from(ExtractedNoteCommitment::from_bytes(&output.cm))
                        .ok_or(WalletError::InvalidData("invalid sapling note commitment"))?;
                    let node = SaplingNode::from_cmu(&cmu);
                    self.sapling_tree
                        .append(node)
                        .map_err(|_| WalletError::InvalidData("sapling tree append failed"))?;
                    for witness in self.sapling_witnesses.values_mut() {
                        witness.append(node).map_err(|_| {
                            WalletError::InvalidData("sapling witness append failed")
                        })?;
                    }
                    self.sapling_next_position = self.sapling_next_position.saturating_add(1);
                    if let Some(note_record) =
                        scan_sapling_output(&scan_keys, output, position, height)
                    {
                        let note_key = (txid, out_index as u32);
                        let witness =
                            SaplingIncrementalWitness::from_tree(self.sapling_tree.clone())
                                .ok_or(WalletError::InvalidData("sapling witness state missing"))?;
                        match self.sapling_notes.entry(note_key) {
                            std::collections::btree_map::Entry::Vacant(entry) => {
                                entry.insert(note_record);
                                self.sapling_witnesses.insert(note_key, witness);
                            }
                            std::collections::btree_map::Entry::Occupied(_) => {
                                self.sapling_witnesses.entry(note_key).or_insert(witness);
                            }
                        }
                    }
                }
            }

            self.sapling_scan_height = height;
            self.sapling_scan_hash = hash;
            height = height.saturating_add(1);
        }

        let changed = self.sapling_scan_height != prev_scan_height
            || self.sapling_scan_hash != prev_scan_hash
            || self.sapling_next_position != prev_next_position
            || self.sapling_notes != prev_notes
            || self.sapling_tree != prev_tree
            || self.sapling_witnesses.len() != prev_witnesses.len()
            || !self.sapling_witnesses.keys().eq(prev_witnesses.keys());

        if changed {
            if let Err(err) = self.save() {
                self.sapling_scan_height = prev_scan_height;
                self.sapling_scan_hash = prev_scan_hash;
                self.sapling_next_position = prev_next_position;
                self.sapling_notes = prev_notes;
                self.sapling_tree = prev_tree;
                self.sapling_witnesses = prev_witnesses;
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
        }

        Ok(())
    }

    pub fn generate_new_sapling_address_bytes(&mut self) -> Result<[u8; 43], WalletError> {
        self.lock_if_expired();
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to generate Sapling addresses while wallet integrity alert is active",
            ));
        }
        let mut inserted_at_zero = false;
        let mut target_idx = 0usize;
        if let Some(hd_seed) = self.hd_seed.as_ref() {
            // Ensure HD Sapling account 0 (`m/32'/19167'/0'`) is always derived and used as the
            // primary Sapling key even if an external spending key was imported first.
            let extsk_bytes = hd_seed
                .derive_sapling_extsk(0)
                .map_err(|_| WalletError::InvalidData("HD Sapling ZIP-32 derivation failed"))?;
            let extfvk = sapling_extfvk_from_extsk(&extsk_bytes)?;
            if let Some(pos) = self.sapling_keys.iter().position(|e| e.extfvk == extfvk) {
                target_idx = pos;
            } else {
                self.sapling_keys.insert(
                    0,
                    SaplingKeyEntry {
                        extfvk,
                        extsk: Some(*extsk_bytes),
                        next_diversifier_index: [0u8; 11],
                    },
                );
                inserted_at_zero = true;
                target_idx = 0;
            }
        } else if self.sapling_keys.is_empty() {
            self.require_unlocked()?;
            let seed = crate::crypto_rng::random_array::<32>()
                .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
            let extsk = ExtendedSpendingKey::master(&*seed);
            let extsk_bytes = Zeroizing::new(extsk.to_bytes());
            let extfvk = sapling_extfvk_from_extsk(&extsk_bytes)?;
            self.sapling_keys.insert(
                0,
                SaplingKeyEntry {
                    extfvk,
                    extsk: Some(*extsk_bytes),
                    next_diversifier_index: [0u8; 11],
                },
            );
            inserted_at_zero = true;
            target_idx = 0;
        }

        let entry = self
            .sapling_keys
            .get_mut(target_idx)
            .ok_or(WalletError::InvalidData("sapling key state missing"))?;
        let prev_entry = entry.clone();

        let extfvk =
            sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                .map_err(|_| WalletError::InvalidData("invalid sapling viewing key encoding"))?;
        let dfvk = extfvk.to_diversifiable_full_viewing_key();

        let start_index = DiversifierIndex::from(entry.next_diversifier_index);
        let (found_index, address) =
            dfvk.find_address(start_index)
                .ok_or(WalletError::InvalidData(
                    "sapling diversifier space exhausted",
                ))?;

        let mut next_index = found_index;
        next_index
            .increment()
            .map_err(|_| WalletError::InvalidData("sapling diversifier index overflow"))?;
        entry.next_diversifier_index = *next_index.as_bytes();

        if let Err(err) = self.save() {
            if inserted_at_zero {
                self.sapling_keys.remove(0);
            } else if let Some(slot) = self.sapling_keys.get_mut(target_idx) {
                *slot = prev_entry;
            }
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(address.to_bytes())
    }

    pub fn sapling_addresses_bytes(&self) -> Result<Vec<[u8; 43]>, WalletError> {
        let mut out = Vec::new();

        for entry in &self.sapling_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();

            let mut index = DiversifierIndex::from([0u8; 11]);
            let stop = DiversifierIndex::from(entry.next_diversifier_index);

            while index < stop {
                let Some((found_index, address)) = dfvk.find_address(index) else {
                    return Err(WalletError::InvalidData(
                        "sapling diversifier space exhausted",
                    ));
                };
                if found_index >= stop {
                    break;
                }
                out.push(address.to_bytes());
                index = found_index;
                index
                    .increment()
                    .map_err(|_| WalletError::InvalidData("sapling diversifier index overflow"))?;
            }
        }

        Ok(out)
    }

    pub fn sapling_viewing_addresses_bytes(&self) -> Result<Vec<[u8; 43]>, WalletError> {
        let mut out = Vec::new();

        for entry in &self.sapling_viewing_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();

            let mut index = DiversifierIndex::from([0u8; 11]);
            let stop = DiversifierIndex::from(entry.next_diversifier_index);

            while index < stop {
                let Some((found_index, address)) = dfvk.find_address(index) else {
                    return Err(WalletError::InvalidData(
                        "sapling diversifier space exhausted",
                    ));
                };
                if found_index >= stop {
                    break;
                }
                out.push(address.to_bytes());
                index = found_index;
                index
                    .increment()
                    .map_err(|_| WalletError::InvalidData("sapling diversifier index overflow"))?;
            }
        }

        Ok(out)
    }

    pub fn sapling_extsk_for_address(
        &self,
        bytes: &[u8; 43],
    ) -> Result<Option<[u8; 169]>, WalletError> {
        self.require_unlocked_ref()?;
        let Some(addr) = PaymentAddress::from_bytes(bytes) else {
            return Ok(None);
        };

        for entry in &self.sapling_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();
            if dfvk.decrypt_diversifier(&addr).is_some() {
                let extsk = entry.extsk.ok_or(WalletError::WalletLocked)?;
                return Ok(Some(extsk));
            }
        }

        Ok(None)
    }

    pub fn sapling_extfvk_for_address(
        &self,
        bytes: &[u8; 43],
    ) -> Result<Option<[u8; 169]>, WalletError> {
        let Some(addr) = PaymentAddress::from_bytes(bytes) else {
            return Ok(None);
        };

        for entry in &self.sapling_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();
            if dfvk.decrypt_diversifier(&addr).is_some() {
                return Ok(Some(entry.extfvk));
            }
        }

        for entry in &self.sapling_viewing_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();
            if dfvk.decrypt_diversifier(&addr).is_some() {
                return Ok(Some(entry.extfvk));
            }
        }

        Ok(None)
    }

    pub fn import_sapling_spending_key_str(
        &mut self,
        zkey: &str,
    ) -> Result<ImportedSaplingResult, WalletError> {
        self.require_unlocked()?;
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to import spending key while wallet integrity alert is active",
            ));
        }
        let extsk =
            parse_sapling_extsk_bech32(zkey, self.network).map_err(WalletError::InvalidData)?;
        let extfvk = sapling_extfvk_from_extsk(&extsk)?;
        let extfvk_parsed = sapling_crypto::zip32::ExtendedFullViewingKey::read(extfvk.as_slice())
            .map_err(|_| WalletError::InvalidData("invalid sapling viewing key encoding"))?;
        let (_, addr) = extfvk_parsed.default_address();
        let hrp = Hrp::parse(sapling_address_hrp(self.network))
            .map_err(|_| WalletError::InvalidData("invalid sapling address hrp"))?;
        let address = bech32::encode::<Bech32>(hrp, addr.to_bytes().as_slice())
            .map_err(|_| WalletError::InvalidData("failed to encode sapling address"))?;
        let was_new = self.import_sapling_extsk(*extsk)?;
        let is_imported_standalone = self.hd_meta.is_some()
            && self
                .sapling_keys
                .iter()
                .position(|e| e.extfvk == extfvk)
                .is_some_and(|idx| idx > 0);
        Ok(ImportedSaplingResult {
            address,
            was_new,
            is_imported_standalone,
        })
    }

    pub fn import_sapling_extsk(&mut self, mut extsk: [u8; 169]) -> Result<bool, WalletError> {
        let secret = Zeroizing::new(extsk);
        extsk.zeroize();
        self.require_unlocked()?;
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to import spending key while wallet integrity alert is active",
            ));
        }
        let _ = ExtendedSpendingKey::from_bytes(&*secret)
            .map_err(|_| WalletError::InvalidData("invalid sapling spending key encoding"))?;
        let extfvk = sapling_extfvk_from_extsk(&secret)?;

        if let Some(existing_idx) = self.sapling_keys.iter().position(|e| e.extfvk == extfvk) {
            if self.sapling_keys[existing_idx].extsk.is_some() {
                let prev_viewing = self.sapling_viewing_keys.clone();
                if self.sapling_viewing_keys.iter().any(|v| v.extfvk == extfvk) {
                    self.sapling_viewing_keys.retain(|v| v.extfvk != extfvk);
                    if let Err(err) = self.save() {
                        self.sapling_viewing_keys = prev_viewing;
                        return Err(err);
                    }
                    self.revision = self.revision.saturating_add(1);
                }
                return Ok(false);
            }
            // Recover an orphaned Sapling key whose spending key was missing.
            let prev_sapling_keys = self.sapling_keys.clone();
            let prev_viewing = self.sapling_viewing_keys.clone();
            let was_orphaned = self.orphaned_sapling_keys.remove(&extfvk);
            self.sapling_keys[existing_idx].extsk = Some(*secret);
            self.sapling_viewing_keys.retain(|v| v.extfvk != extfvk);
            if let Err(err) = self.save() {
                self.sapling_keys = prev_sapling_keys;
                self.sapling_viewing_keys = prev_viewing;
                if was_orphaned {
                    self.orphaned_sapling_keys.insert(extfvk);
                }
                return Err(err);
            }
            self.revision = self.revision.saturating_add(1);
            return Ok(true);
        }

        let prev_sapling_keys = self.sapling_keys.clone();
        let prev_viewing = self.sapling_viewing_keys.clone();
        // Materialize HD Sapling account 0 (`m/32'/19167'/0'`) at index 0 before appending the
        // imported key so locked `z_getnewaddress` continues deriving from the wallet's HD seed
        // rather than the imported key.
        let mut import_is_hd_account_zero = false;
        if let Some(seed) = self.hd_seed.as_ref() {
            let hd_extsk = seed
                .derive_sapling_extsk(0)
                .map_err(|_| WalletError::InvalidData("HD Sapling ZIP-32 derivation failed"))?;
            let hd_extfvk = sapling_extfvk_from_extsk(&hd_extsk)?;
            if hd_extfvk == extfvk {
                import_is_hd_account_zero = true;
            } else if let Some(pos) = self.sapling_keys.iter().position(|e| e.extfvk == hd_extfvk) {
                if pos != 0 {
                    let entry = self.sapling_keys.remove(pos);
                    self.sapling_keys.insert(0, entry);
                }
            } else {
                self.sapling_keys.insert(
                    0,
                    SaplingKeyEntry {
                        extfvk: hd_extfvk,
                        extsk: Some(*hd_extsk),
                        next_diversifier_index: [0u8; 11],
                    },
                );
            }
        }
        let extfvk_parsed = sapling_crypto::zip32::ExtendedFullViewingKey::read(extfvk.as_slice())
            .map_err(|_| WalletError::InvalidData("invalid sapling viewing key encoding"))?;
        let (default_index, _) = extfvk_parsed.default_address();
        let mut next_index = default_index;
        next_index
            .increment()
            .map_err(|_| WalletError::InvalidData("sapling diversifier index overflow"))?;
        let new_entry = SaplingKeyEntry {
            extfvk,
            extsk: Some(*secret),
            next_diversifier_index: *next_index.as_bytes(),
        };
        if import_is_hd_account_zero {
            self.sapling_keys.insert(0, new_entry);
        } else {
            self.sapling_keys.push(new_entry);
        }
        self.sapling_viewing_keys.retain(|v| v.extfvk != extfvk);

        if let Err(err) = self.save() {
            self.sapling_keys = prev_sapling_keys;
            self.sapling_viewing_keys = prev_viewing;
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(true)
    }

    pub fn import_sapling_extfvk(&mut self, extfvk: [u8; 169]) -> Result<bool, WalletError> {
        self.lock_if_expired();
        let extfvk_parsed = sapling_crypto::zip32::ExtendedFullViewingKey::read(extfvk.as_slice())
            .map_err(|_| WalletError::InvalidData("invalid sapling viewing key encoding"))?;

        if self
            .sapling_viewing_keys
            .iter()
            .any(|entry| entry.extfvk == extfvk)
        {
            return Ok(false);
        }

        let (default_index, _) = extfvk_parsed.default_address();
        let mut next_index = default_index;
        next_index
            .increment()
            .map_err(|_| WalletError::InvalidData("sapling diversifier index overflow"))?;

        let next_diversifier_index = *next_index.as_bytes();

        let prev_len = self.sapling_viewing_keys.len();
        self.sapling_viewing_keys.push(SaplingViewingKeyEntry {
            extfvk,
            next_diversifier_index,
        });

        if let Err(err) = self.save() {
            self.sapling_viewing_keys.truncate(prev_len);
            return Err(err);
        }

        self.revision = self.revision.saturating_add(1);
        Ok(true)
    }

    pub fn sapling_address_is_mine(&self, bytes: &[u8; 43]) -> Result<bool, WalletError> {
        let Some(addr) = PaymentAddress::from_bytes(bytes) else {
            return Ok(false);
        };

        for entry in &self.sapling_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();
            if dfvk.decrypt_diversifier(&addr).is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn sapling_address_is_watchonly(&self, bytes: &[u8; 43]) -> Result<bool, WalletError> {
        if self.sapling_address_is_mine(bytes)? {
            return Ok(false);
        }

        let Some(addr) = PaymentAddress::from_bytes(bytes) else {
            return Ok(false);
        };

        for entry in &self.sapling_viewing_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let dfvk = extfvk.to_diversifiable_full_viewing_key();
            if dfvk.decrypt_diversifier(&addr).is_some() {
                return Ok(true);
            }
        }

        Ok(false)
    }

    pub fn refill_keypool(&mut self, newsize: usize) -> Result<(), WalletError> {
        if newsize > MAX_KEYPOOL_SIZE {
            return Err(WalletError::InvalidData(
                "keypool size exceeds maximum allowed",
            ));
        }
        self.require_unlocked()?;
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to refill keypool while wallet integrity alert is active",
            ));
        }
        if self.keypool.len() >= newsize {
            return Ok(());
        }
        let prev_len = self.keypool.len();
        let prev_hd_meta = self.hd_meta.clone();
        let mut existing = self.all_transparent_key_hashes();
        while self.keypool.len() < newsize {
            let key = match self.derive_next_hd_transparent_key(false, &mut existing)? {
                Some(key) => key,
                None => generate_unique_key_with_set(true, &mut existing)?,
            };
            let created_at = current_unix_seconds();
            self.keypool.push_back(KeyPoolEntry { key, created_at });
        }
        if let Err(err) = self.save() {
            while self.keypool.len() > prev_len {
                self.keypool.pop_back();
            }
            self.hd_meta = prev_hd_meta;
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    fn derive_next_hd_transparent_key(
        &mut self,
        is_change: bool,
        existing: &mut HashSet<[u8; 20]>,
    ) -> Result<Option<WalletKey>, WalletError> {
        let (Some(hd_seed), Some(hd_meta)) = (self.hd_seed.as_ref(), self.hd_meta.as_mut()) else {
            return Ok(None);
        };
        let mut idx = if is_change {
            hd_meta.next_change_index
        } else {
            hd_meta.next_receive_index
        };
        loop {
            if idx > MAX_UNHARDENED_HD_INDEX {
                return Err(WalletError::InvalidData(
                    "HD key derivation index exhausted",
                ));
            }
            let (secret, used_idx) = hd_seed
                .derive_transparent_key(is_change, idx)
                .map_err(|_| WalletError::InvalidData("HD transparent key derivation failed"))?;
            idx = used_idx
                .checked_add(1)
                .filter(|&v| v <= MAX_UNHARDENED_HD_INDEX)
                .ok_or(WalletError::InvalidData(
                    "HD key derivation index exhausted",
                ))?;
            let key = WalletKey::from_secret(*secret, true)?;
            if existing.insert(key.key_hash) {
                if is_change {
                    hd_meta.next_change_index = idx;
                } else {
                    hd_meta.next_receive_index = idx;
                }
                return Ok(Some(key));
            }
        }
    }

    fn reserve_from_keypool_or_generate(
        &mut self,
        compressed: bool,
        is_change: bool,
    ) -> Result<String, WalletError> {
        self.lock_if_expired();
        if self.integrity_alert.is_some() {
            return Err(WalletError::InvalidData(
                "refusing to generate addresses while wallet integrity alert is active",
            ));
        }
        let prev_key_len = self.keys.len();
        let prev_hd_meta = self.hd_meta.clone();
        let mut change_added = None;

        // When unlocked on an HD wallet, derive compressed change addresses directly on the
        // standard BIP-44 internal chain (m/44'/19167'/0'/1/i). When locked, change falls back
        // to the pre-derived HD keypool so locked sends remain recoverable from the same seed.
        let use_hd_change_chain =
            is_change && compressed && self.hd_seed.is_some() && self.can_generate_keys();

        let mut dropped_orphaned = Vec::new();
        let popped = if compressed && !use_hd_change_chain {
            loop {
                let Some(entry) = self.keypool.pop_front() else {
                    break None;
                };
                let is_orphaned = self.orphaned_transparent_keys.contains(&entry.key.key_hash)
                    || (self.can_generate_keys() && entry.key.secret.is_none());
                if is_orphaned {
                    dropped_orphaned.push(entry);
                    continue;
                }
                break Some(entry);
            }
        } else {
            None
        };
        let mut reserved = match popped.as_ref() {
            Some(entry) => entry.key.clone(),
            None => {
                if let Err(err) = self.require_unlocked() {
                    for entry in dropped_orphaned.into_iter().rev() {
                        self.keypool.push_front(entry);
                    }
                    return Err(err);
                }
                let mut existing = self.all_transparent_key_hashes();
                let derived = if compressed {
                    self.derive_next_hd_transparent_key(is_change, &mut existing)
                } else {
                    Ok(None)
                };
                match derived {
                    Ok(Some(key)) => key,
                    Ok(None) => match generate_unique_key_with_set(compressed, &mut existing) {
                        Ok(key) => key,
                        Err(err) => {
                            self.hd_meta = prev_hd_meta;
                            for entry in dropped_orphaned.into_iter().rev() {
                                self.keypool.push_front(entry);
                            }
                            return Err(err);
                        }
                    },
                    Err(err) => {
                        self.hd_meta = prev_hd_meta;
                        for entry in dropped_orphaned.into_iter().rev() {
                            self.keypool.push_front(entry);
                        }
                        return Err(err);
                    }
                }
            }
        };

        let added_keypool = if self.can_generate_keys() {
            match self.ensure_keypool_minimum(DEFAULT_KEYPOOL_SIZE) {
                Ok(n) => n,
                Err(err) => {
                    self.hd_meta = prev_hd_meta;
                    if let Some(entry) = popped {
                        self.keypool.push_front(entry);
                    }
                    for entry in dropped_orphaned.into_iter().rev() {
                        self.keypool.push_front(entry);
                    }
                    return Err(err);
                }
            }
        } else {
            if self.is_encrypted() {
                if let Some(secret) = reserved.secret.as_mut() {
                    secret.zeroize();
                }
                reserved.secret = None;
            }
            0
        };

        let address = reserved.address(self.network)?;
        if is_change {
            let key_hash = reserved.p2pkh_key_hash()?;
            if self.change_key_hashes.insert(key_hash) {
                change_added = Some(key_hash);
            }
        }
        self.keys.push(reserved);
        if let Err(err) = self.save() {
            self.keys.truncate(prev_key_len);
            for _ in 0..added_keypool {
                self.keypool.pop_back();
            }
            if let Some(entry) = popped {
                self.keypool.push_front(entry);
            }
            for entry in dropped_orphaned.into_iter().rev() {
                self.keypool.push_front(entry);
            }
            self.hd_meta = prev_hd_meta;
            if let Some(key_hash) = change_added {
                self.change_key_hashes.remove(&key_hash);
            }
            return Err(err);
        }
        self.revision = self.revision.saturating_add(1);
        Ok(address)
    }

    fn ensure_keypool_minimum(&mut self, target: usize) -> Result<usize, WalletError> {
        if self.keypool.len() >= target {
            return Ok(0);
        }
        let mut existing = self.all_transparent_key_hashes();
        let mut added = 0usize;
        while self.keypool.len() < target {
            let key = match self.derive_next_hd_transparent_key(false, &mut existing)? {
                Some(key) => key,
                None => generate_unique_key_with_set(true, &mut existing)?,
            };
            self.keypool.push_back(KeyPoolEntry {
                key,
                created_at: current_unix_seconds(),
            });
            added = added.saturating_add(1);
        }
        Ok(added)
    }

    fn all_transparent_key_hashes(&self) -> HashSet<[u8; 20]> {
        let mut set = HashSet::with_capacity(self.keys.len().saturating_add(self.keypool.len()));
        for key in &self.keys {
            set.insert(key.key_hash);
        }
        for entry in &self.keypool {
            set.insert(entry.key.key_hash);
        }
        set
    }

    #[cfg(test)]
    fn generate_unique_key(&self, compressed: bool) -> Result<WalletKey, WalletError> {
        let mut existing = self.all_transparent_key_hashes();
        generate_unique_key_with_set(compressed, &mut existing)
    }

    pub fn scripts_for_filter(&self, addresses: &[String]) -> Result<Vec<Vec<u8>>, WalletError> {
        if addresses.is_empty() {
            return self.all_script_pubkeys();
        }
        let allow: HashSet<&str> = addresses.iter().map(|s| s.as_str()).collect();
        let mut out = Vec::new();
        for key in &self.keys {
            let addr = key.address(self.network)?;
            if allow.contains(addr.as_str()) {
                out.push(key.p2pkh_script_pubkey()?);
            }
        }
        for redeem_script in self.redeem_scripts.values() {
            let script_pubkey = p2sh_script_pubkey_from_redeem_script(redeem_script);
            if let Some(addr) = script_pubkey_to_address(&script_pubkey, self.network) {
                if allow.contains(addr.as_str()) {
                    out.push(script_pubkey);
                }
            }
        }
        for script_pubkey in &self.watch_scripts {
            if let Some(addr) = script_pubkey_to_address(script_pubkey, self.network) {
                if allow.contains(addr.as_str()) {
                    out.push(script_pubkey.clone());
                }
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    pub fn signing_key_for_script_pubkey(
        &self,
        script_pubkey: &[u8],
    ) -> Result<Option<(SecretKey, Vec<u8>)>, WalletError> {
        self.require_unlocked_ref()?;
        for key in &self.keys {
            if key.p2pkh_script_pubkey()?.as_slice() != script_pubkey {
                continue;
            }
            let secret = key.secret_key()?;
            let pubkey = key.pubkey_bytes()?;
            return Ok(Some((secret, pubkey)));
        }
        Ok(None)
    }

    pub fn sign_message(
        &self,
        address: &str,
        message: &[u8],
    ) -> Result<Option<Vec<u8>>, WalletError> {
        self.require_unlocked_ref()?;
        for key in &self.keys {
            if key.address(self.network)? != address {
                continue;
            }
            let secret = key.secret_key()?;
            let digest = signed_message_hash(message);
            let msg = Message::from_digest_slice(&digest)
                .map_err(|_| WalletError::InvalidData("invalid message digest"))?;
            let sig = crate::crypto_rng::sign_ecdsa_recoverable_hedged(&msg, &secret)
                .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
            let (rec_id, bytes) = sig.serialize_compact();
            let mut out = [0u8; 65];
            let header = 27u8
                .saturating_add(rec_id.to_i32() as u8)
                .saturating_add(if key.compressed { 4 } else { 0 });
            out[0] = header;
            out[1..].copy_from_slice(&bytes);
            return Ok(Some(out.to_vec()));
        }
        Ok(None)
    }

    pub fn backup_to(&mut self, destination: &Path) -> Result<(), WalletError> {
        self.lock_if_expired();
        if destination
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(WalletError::InvalidData(
                "backup destination must not contain parent directory traversal",
            ));
        }
        if let Ok(meta) = fs::symlink_metadata(destination) {
            if meta.file_type().is_symlink() {
                return Err(WalletError::InvalidData(
                    "backup destination must not be a symlink",
                ));
            }
            if meta.is_dir() {
                return Err(WalletError::InvalidData(
                    "backup destination is a directory",
                ));
            }
            return Err(WalletError::InvalidData(
                "refusing to overwrite existing backup destination",
            ));
        }

        // Flush latest state before checking canonical paths and copying.
        self.save()?;

        let src_canonical = fs::canonicalize(&self.path)?;
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent_meta = fs::symlink_metadata(parent)
            .map_err(|_| WalletError::InvalidData("backup destination directory does not exist"))?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(WalletError::InvalidData(
                "backup destination directory must be a real directory (not a symlink)",
            ));
        }
        let file_name = destination
            .file_name()
            .ok_or(WalletError::InvalidData("invalid backup destination"))?;
        let dst_canonical = fs::canonicalize(parent)?.join(file_name);
        if dst_canonical == src_canonical {
            return Err(WalletError::InvalidData(
                "backup destination must differ from wallet.dat",
            ));
        }

        let bytes = Zeroizing::new(fs::read(&src_canonical)?);
        write_private_file_new_in_existing_dir(destination, &bytes)?;
        Ok(())
    }

    /// Computes a canonical 32-byte HMAC-SHA256 over the security-critical public index
    /// (transparent key union `keys ∪ keypool`, Sapling `extfvk`s, immutable HD seed identity,
    /// AEAD nonce, and ciphertext digest). Because locked `getnewaddress` only moves entries from
    /// `keypool` to `keys`, this MAC remains invariant across locked saves while detecting any
    /// tampered keypool/viewing/HD entry or ciphertext swap on unlock (M1).
    fn compute_security_index_mac(
        &self,
        dek: &[u8; 32],
        nonce: &[u8; WALLET_ENCRYPTION_NONCE_BYTES],
        ciphertext: &[u8],
    ) -> [u8; 32] {
        let mut key_msg = Vec::with_capacity(40);
        key_msg.extend_from_slice(b"fluxd-wallet-header-mac-v1:");
        key_msg.extend_from_slice(&wallet_secrets_aad(self.network));
        let mac_key = Zeroizing::new(hmac_sha256(dek, &key_msg));

        let mut transparent: Vec<([u8; 20], bool)> =
            Vec::with_capacity(self.keys.len().saturating_add(self.keypool.len()));
        for key in &self.keys {
            transparent.push((key.key_hash, key.compressed));
        }
        for entry in &self.keypool {
            transparent.push((entry.key.key_hash, entry.key.compressed));
        }
        transparent.sort_unstable();
        transparent.dedup();

        // Preserve exact `self.sapling_keys` order in the header MAC so index 0 (the primary
        // Sapling account used for locked `z_getnewaddress`) cannot be swapped with an imported key.
        let mut sapling: Vec<[u8; 169]> = Vec::with_capacity(self.sapling_keys.len());
        let mut seen_sapling: HashSet<[u8; 169]> = HashSet::with_capacity(self.sapling_keys.len());
        for entry in &self.sapling_keys {
            if seen_sapling.insert(entry.extfvk) {
                sapling.push(entry.extfvk);
            }
        }

        let mut msg = Encoder::new();
        msg.write_u8(encode_network(self.network));
        msg.write_varint(transparent.len() as u64);
        for (hash, compressed) in transparent {
            msg.write_bytes(&hash);
            msg.write_u8(if compressed { 1 } else { 0 });
        }
        msg.write_varint(sapling.len() as u64);
        for extfvk in sapling {
            msg.write_bytes(&extfvk);
        }
        // M3: Authenticate imported key set, complete HD public metadata (including derivation
        // indices, birthday height, and backup flag), and retired seed fingerprints. All of these
        // fields are invariant across locked saves.
        msg.write_varint(self.imported_key_hashes.len() as u64);
        for key_hash in &self.imported_key_hashes {
            msg.write_bytes(key_hash);
        }
        match self.hd_meta.as_ref() {
            Some(meta) => {
                msg.write_u8(1);
                msg.write_u8(meta.scheme_id);
                msg.write_bytes(&meta.fingerprint);
                msg.write_i32_le(meta.birthday_height);
                msg.write_u32_le(meta.next_receive_index);
                msg.write_u32_le(meta.next_change_index);
                msg.write_u8(if meta.has_passphrase { 1 } else { 0 });
                msg.write_u8(if meta.seed_backed_up { 1 } else { 0 });
            }
            None => msg.write_u8(0),
        }
        msg.write_varint(self.retired_hd_fingerprints.len() as u64);
        for (fp, has_passphrase) in &self.retired_hd_fingerprints {
            msg.write_bytes(fp);
            msg.write_u8(if *has_passphrase { 1 } else { 0 });
        }
        msg.write_bytes(nonce);
        let ct_digest = sha256(ciphertext);
        msg.write_bytes(&ct_digest);

        let payload = msg.into_inner();
        hmac_sha256(&*mac_key, &payload)
    }

    fn encode_secrets_blob(
        &self,
        require_header_mac: bool,
    ) -> Result<Zeroizing<Vec<u8>>, WalletError> {
        let mut transparent: Vec<(Zeroizing<[u8; 32]>, bool)> = Vec::new();
        for key in &self.keys {
            if let Some(secret) = key.secret {
                transparent.push((Zeroizing::new(secret), key.compressed));
            } else if self.orphaned_transparent_keys.contains(&key.key_hash) {
                continue;
            } else {
                return Err(WalletError::WalletLocked);
            }
        }
        for entry in &self.keypool {
            if let Some(secret) = entry.key.secret {
                transparent.push((Zeroizing::new(secret), entry.key.compressed));
            } else if self.orphaned_transparent_keys.contains(&entry.key.key_hash) {
                continue;
            } else {
                return Err(WalletError::WalletLocked);
            }
        }
        // L4: `sort_unstable_by` sorts in place without allocating an unzeroized scratch buffer.
        transparent.sort_unstable_by(|a, b| (*a.0).cmp(&*b.0).then_with(|| a.1.cmp(&b.1)));
        transparent.dedup_by(|a, b| *a.0 == *b.0 && a.1 == b.1);

        let mut sapling: Vec<Zeroizing<[u8; 169]>> = Vec::new();
        for entry in &self.sapling_keys {
            if let Some(extsk) = entry.extsk {
                sapling.push(Zeroizing::new(extsk));
            } else if self.orphaned_sapling_keys.contains(&entry.extfvk) {
                continue;
            } else {
                return Err(WalletError::WalletLocked);
            }
        }
        sapling.sort_unstable_by(|a, b| a.as_slice().cmp(b.as_slice()));
        sapling.dedup_by(|a, b| a.as_slice() == b.as_slice());

        // Pre-size exact upper-bound output capacity to prevent reallocations from leaving
        // unzeroized secret copies on the heap.
        let hd_cap = self.hd_seed.as_ref().map_or(0, |s| 80 + s.entropy.len())
            + self
                .retired_hd_seeds
                .iter()
                .map(|s| 80 + s.entropy.len())
                .sum::<usize>();
        let estimated_cap =
            64 + transparent.len() * 33 + sapling.len() * 169 + hd_cap + self.keys.len() * 20 + 9;
        let mut out = Zeroizing::new(Vec::with_capacity(estimated_cap));
        let write_varint = |buf: &mut Vec<u8>, value: u64| match value {
            0..=0xfc => buf.push(value as u8),
            0xfd..=0xffff => {
                buf.push(0xfd);
                buf.extend_from_slice(&(value as u16).to_le_bytes());
            }
            0x1_0000..=0xffff_ffff => {
                buf.push(0xfe);
                buf.extend_from_slice(&(value as u32).to_le_bytes());
            }
            _ => {
                buf.push(0xff);
                buf.extend_from_slice(&value.to_le_bytes());
            }
        };
        let write_hd_seed = |buf: &mut Vec<u8>, seed: &HdMasterSeed| {
            buf.push(seed.scheme_id);
            write_varint(buf, seed.entropy.len() as u64);
            buf.extend_from_slice(seed.entropy.as_slice());
            buf.extend_from_slice(seed.seed.as_ref());
            buf.extend_from_slice(&seed.fingerprint);
            buf.push(if seed.has_passphrase { 1 } else { 0 });
        };

        out.extend_from_slice(&WALLET_SECRETS_VERSION.to_le_bytes());
        write_varint(&mut out, transparent.len() as u64);
        for (secret, compressed) in transparent {
            out.extend_from_slice(secret.as_ref());
            out.push(if compressed { 1 } else { 0 });
        }
        write_varint(&mut out, sapling.len() as u64);
        for extsk in sapling {
            out.extend_from_slice(extsk.as_ref());
        }
        let mut flags = 0u8;
        if self.sidecars_sealed {
            flags |= 0x01;
        }
        if require_header_mac {
            flags |= 0x02;
        }
        out.push(flags);
        match self.hd_seed.as_ref() {
            Some(seed) => {
                out.push(1);
                write_hd_seed(&mut out, seed);
            }
            None => out.push(0),
        }
        write_varint(&mut out, self.retired_hd_seeds.len() as u64);
        for retired in &self.retired_hd_seeds {
            write_hd_seed(&mut out, retired);
        }
        // N4: Record already-issued transparent key hashes inside the AEAD secrets blob so
        // an attacker cannot move an issued key back into `keypool` to force address reuse.
        let mut issued_hashes: Vec<[u8; 20]> = self.keys.iter().map(|k| k.key_hash).collect();
        issued_hashes.sort_unstable();
        issued_hashes.dedup();
        write_varint(&mut out, issued_hashes.len() as u64);
        for hash in issued_hashes {
            out.extend_from_slice(&hash);
        }
        debug_assert!(
            out.len() <= estimated_cap,
            "encode_secrets_blob exceeded preallocated capacity ({} > {estimated_cap})",
            out.len()
        );
        Ok(out)
    }

    fn apply_secrets_blob(&mut self, blob: &[u8]) -> Result<(), WalletError> {
        let mut decoder = Decoder::new(blob);
        let version = decoder.read_u32_le()?;
        if version != WALLET_SECRETS_VERSION_V1 && version != WALLET_SECRETS_VERSION {
            return Err(WalletError::InvalidData(
                "unsupported wallet secrets version",
            ));
        }

        let transparent_count = decoder.read_varint()?;
        let transparent_count = usize::try_from(transparent_count)
            .map_err(|_| WalletError::InvalidData("wallet secrets key count too large"))?;
        let mut transparent = HashMap::<[u8; 20], (Zeroizing<[u8; 32]>, bool)>::with_capacity(
            transparent_count.min(8192),
        );
        for _ in 0..transparent_count {
            let secret = Zeroizing::new(decoder.read_fixed::<32>()?);
            let compressed = decoder.read_bool()?;
            let key = WalletKey::from_secret(*secret, compressed)?;
            transparent.insert(key.key_hash, (secret, compressed));
        }

        let sapling_count = decoder.read_varint()?;
        let sapling_count = usize::try_from(sapling_count)
            .map_err(|_| WalletError::InvalidData("wallet secrets sapling count too large"))?;
        let mut sapling =
            HashMap::<[u8; 169], Zeroizing<[u8; 169]>>::with_capacity(sapling_count.min(64));
        for _ in 0..sapling_count {
            let extsk_bytes = Zeroizing::new(decoder.read_fixed::<169>()?);
            let extfvk = sapling_extfvk_from_extsk(&extsk_bytes)?;
            sapling.insert(extfvk, extsk_bytes);
        }

        let mut decoded_sidecars_sealed = false;
        let mut decoded_require_header_mac = false;
        let mut decoded_hd_seed: Option<HdMasterSeed> = None;
        let mut decoded_retired_hd_seeds: Vec<HdMasterSeed> = Vec::new();
        let mut decoded_issued_hashes: HashSet<[u8; 20]> = HashSet::new();
        if version >= WALLET_SECRETS_VERSION {
            let flags = decoder.read_u8()?;
            decoded_sidecars_sealed = (flags & 0x01) != 0;
            decoded_require_header_mac = (flags & 0x02) != 0;
            let read_hd_seed = |dec: &mut Decoder<'_>| -> Result<HdMasterSeed, WalletError> {
                let scheme_id = dec.read_u8()?;
                let entropy_buf = Zeroizing::new(dec.read_var_bytes()?);
                if !matches!(entropy_buf.len(), 16 | 20 | 24 | 28 | 32) {
                    return Err(WalletError::InvalidData("invalid HD seed entropy length"));
                }
                let seed_buf = Zeroizing::new(dec.read_fixed::<64>()?);
                let fingerprint = dec.read_fixed::<4>()?;
                let has_passphrase = dec.read_bool()?;
                let parsed = HdMasterSeed {
                    scheme_id,
                    entropy: entropy_buf.to_vec(),
                    seed: *seed_buf,
                    fingerprint,
                    has_passphrase,
                };
                // Verify fingerprint matches stored 64-byte master seed.
                let expected_fp = crate::hd_wallet::HdExtPrivKey::from_seed(&parsed.seed)
                    .map_err(|_| WalletError::InvalidData("invalid HD master seed"))?
                    .fingerprint()
                    .map_err(|_| WalletError::InvalidData("invalid HD master seed"))?;
                if expected_fp != parsed.fingerprint {
                    return Err(WalletError::InvalidData(
                        "HD master seed fingerprint mismatch",
                    ));
                }
                Ok(parsed)
            };
            if decoder.read_bool()? {
                decoded_hd_seed = Some(read_hd_seed(&mut decoder)?);
            }
            let retired_count = decoder.read_varint()?;
            let retired_count = usize::try_from(retired_count)
                .map_err(|_| WalletError::InvalidData("retired HD seed count too large"))?;
            if retired_count > 64 {
                return Err(WalletError::InvalidData(
                    "retired HD seed count exceeds limit",
                ));
            }
            decoded_retired_hd_seeds.reserve(retired_count);
            for _ in 0..retired_count {
                decoded_retired_hd_seeds.push(read_hd_seed(&mut decoder)?);
            }
            if !decoder.is_empty() {
                let issued_count = usize::try_from(decoder.read_varint()?).map_err(|_| {
                    WalletError::InvalidData("wallet secrets issued key count too large")
                })?;
                decoded_issued_hashes.reserve(issued_count.min(8192));
                for _ in 0..issued_count {
                    decoded_issued_hashes.insert(decoder.read_fixed::<20>()?);
                }
            }
        }

        if !decoder.is_empty() {
            return Err(WalletError::InvalidData(
                "wallet secrets blob has trailing bytes",
            ));
        }

        // N4: Refuse unlock if an attacker moved an already-issued key back into `keypool`.
        if self.is_encrypted()
            && !decoded_issued_hashes.is_empty()
            && self
                .keypool
                .iter()
                .any(|entry| decoded_issued_hashes.contains(&entry.key.key_hash))
        {
            let alert =
                "wallet.dat keypool contains an already-issued key; possible tampering or address-reuse downgrade"
                    .to_string();
            log_error!("{alert}");
            self.integrity_alert = Some(alert);
            return Err(WalletError::InvalidData(
                "wallet.dat keypool contains an already-issued key",
            ));
        }

        // M1 downgrade defense: if the AEAD-authenticated blob requires a header MAC, refuse to
        // unlock if the outer file stripped the MAC or downgraded the format version.
        if decoded_require_header_mac && self.is_encrypted() && self.header_mac.is_none() {
            let alert =
                "wallet.dat integrity MAC missing or file version downgraded; refusing unlock"
                    .to_string();
            log_error!("{alert}");
            self.integrity_alert = Some(alert);
            return Err(WalletError::InvalidData(
                "wallet.dat integrity MAC missing or file version downgraded",
            ));
        }

        // Cross-check active HD seed identity against public hd_meta when both are present.
        if let (Some(seed), Some(meta)) = (decoded_hd_seed.as_ref(), self.hd_meta.as_ref()) {
            if seed.fingerprint != meta.fingerprint || seed.scheme_id != meta.scheme_id {
                let alert =
                    "wallet.dat HD metadata does not match encrypted master seed".to_string();
                log_error!("{alert}");
                self.integrity_alert = Some(alert);
                return Err(WalletError::InvalidData(
                    "wallet.dat HD metadata does not match encrypted master seed",
                ));
            }
        }

        // Apply decrypted secrets to staging copies first so any validation error leaves
        // live wallet state completely untouched.
        let mut staged_keys = self.keys.clone();
        let staged_keypool = self.keypool.clone();
        let mut staged_sapling_keys = self.sapling_keys.clone();
        let mut new_covered_transparent: HashSet<([u8; 20], bool)> = transparent
            .iter()
            .map(|(hash, (_, compressed))| (*hash, *compressed))
            .collect();
        let mut new_covered_sapling: HashSet<[u8; 169]> = sapling.keys().copied().collect();
        let mut new_orphaned_transparent = BTreeSet::new();
        let mut new_orphaned_sapling = BTreeSet::new();
        let mut orphaned_key_addrs: Vec<String> = Vec::new();
        let mut orphaned_pool_addrs: Vec<String> = Vec::new();
        let mut orphaned_pool_count: usize = 0;

        let mut seen_transparent_hashes: HashSet<[u8; 20]> =
            HashSet::with_capacity(staged_keys.len().saturating_add(staged_keypool.len()));

        for key in &mut staged_keys {
            seen_transparent_hashes.insert(key.key_hash);
            let Some((secret, compressed)) = transparent.get(&key.key_hash) else {
                key.secret = None;
                new_orphaned_transparent.insert(key.key_hash);
                if let Ok(addr) = key.address(self.network) {
                    orphaned_key_addrs.push(addr);
                }
                continue;
            };
            if key.compressed != *compressed {
                return Err(WalletError::InvalidData(
                    "wallet secret compression mismatch",
                ));
            }
            key.secret = Some(**secret);
            key.ensure_pubkey_bytes()?;
            key.validate_pubkey_bytes()?;
            new_covered_transparent.insert((key.key_hash, key.compressed));
        }

        let mut retained_keypool = VecDeque::with_capacity(staged_keypool.len());
        for mut entry in staged_keypool {
            seen_transparent_hashes.insert(entry.key.key_hash);
            let Some((secret, compressed)) = transparent.get(&entry.key.key_hash) else {
                entry.key.secret = None;
                new_orphaned_transparent.insert(entry.key.key_hash);
                orphaned_pool_count = orphaned_pool_count.saturating_add(1);
                if let Ok(addr) = entry.key.address(self.network) {
                    orphaned_pool_addrs.push(addr);
                }
                continue;
            };
            if entry.key.compressed != *compressed {
                return Err(WalletError::InvalidData(
                    "wallet keypool compression mismatch",
                ));
            }
            entry.key.secret = Some(**secret);
            entry.key.ensure_pubkey_bytes()?;
            entry.key.validate_pubkey_bytes()?;
            new_covered_transparent.insert((entry.key.key_hash, entry.key.compressed));
            retained_keypool.push_back(entry);
        }
        let staged_keypool = retained_keypool;

        // L6: Treat the encrypted secrets blob as source of truth — reconstruct any secret key
        // missing from a truncated public index so it is never silently lost on the next save.
        let mut recovered_transparent = 0usize;
        let mut missing_transparent_hashes: Vec<[u8; 20]> = transparent
            .keys()
            .filter(|hash| !seen_transparent_hashes.contains(*hash))
            .copied()
            .collect();
        missing_transparent_hashes.sort_unstable();
        for hash in missing_transparent_hashes {
            if let Some((secret, compressed)) = transparent.get(&hash) {
                let recovered = WalletKey::from_secret(**secret, *compressed)?;
                new_covered_transparent.insert((recovered.key_hash, recovered.compressed));
                staged_keys.push(recovered);
                recovered_transparent = recovered_transparent.saturating_add(1);
            }
        }

        let mut seen_sapling_extfvks: HashSet<[u8; 169]> =
            HashSet::with_capacity(staged_sapling_keys.len());
        for entry in &mut staged_sapling_keys {
            seen_sapling_extfvks.insert(entry.extfvk);
            let Some(extsk) = sapling.get(&entry.extfvk) else {
                entry.extsk = None;
                new_orphaned_sapling.insert(entry.extfvk);
                continue;
            };
            entry.extsk = Some(**extsk);
            new_covered_sapling.insert(entry.extfvk);
        }

        let mut recovered_sapling = 0usize;
        let mut missing_sapling: Vec<[u8; 169]> = sapling
            .keys()
            .filter(|extfvk| !seen_sapling_extfvks.contains(*extfvk))
            .copied()
            .collect();
        missing_sapling.sort_unstable();
        for extfvk in missing_sapling {
            if let Some(extsk) = sapling.get(&extfvk) {
                staged_sapling_keys.push(SaplingKeyEntry {
                    extfvk,
                    extsk: Some(**extsk),
                    next_diversifier_index: [0u8; 11],
                });
                new_covered_sapling.insert(extfvk);
                recovered_sapling = recovered_sapling.saturating_add(1);
            }
        }

        if recovered_transparent > 0 || recovered_sapling > 0 {
            log_warn!(
                "Wallet unlock reconstructed {recovered_transparent} transparent and {recovered_sapling} Sapling key(s) present in encrypted secrets but missing from the public index."
            );
        }

        let orphaned_total = new_orphaned_transparent.len() + new_orphaned_sapling.len();
        if orphaned_total > 0 {
            log_error!(
                "Wallet unlock detected {orphaned_total} orphaned public key entry(s) missing secrets from encrypted blob (keys={}, dropped_keypool={}, sapling={}); intact keys remain unlocked and usable. Do not send funds to orphaned addresses: keys={:?}, dropped_keypool={:?}",
                orphaned_key_addrs.len(),
                orphaned_pool_count,
                new_orphaned_sapling.len(),
                orphaned_key_addrs,
                orphaned_pool_addrs
            );
        }

        self.keys = staged_keys;
        self.keypool = staged_keypool;
        self.sapling_keys = staged_sapling_keys;
        self.covered_transparent_keys = new_covered_transparent;
        self.covered_sapling_keys = new_covered_sapling;
        self.orphaned_transparent_keys = new_orphaned_transparent;
        self.orphaned_sapling_keys = new_orphaned_sapling;
        self.sidecars_sealed = decoded_sidecars_sealed;
        self.hd_seed = decoded_hd_seed;
        self.retired_hd_fingerprints = decoded_retired_hd_seeds
            .iter()
            .map(|s| (s.fingerprint, s.has_passphrase))
            .collect();
        self.retired_hd_seeds = decoded_retired_hd_seeds;
        if let (Some(seed), None) = (self.hd_seed.as_ref(), self.hd_meta.as_ref()) {
            // Reconstruct minimal HD metadata if the public index lost hd_meta (L6).
            self.hd_meta = Some(HdPublicMeta {
                scheme_id: seed.scheme_id,
                fingerprint: seed.fingerprint,
                birthday_height: 0,
                next_receive_index: 0,
                next_change_index: 0,
                has_passphrase: seed.has_passphrase,
                seed_backed_up: false,
            });
        }
        Ok(())
    }

    fn refresh_covered_keys_from_memory(&mut self) {
        self.covered_transparent_keys.clear();
        self.covered_sapling_keys.clear();
        for key in &self.keys {
            if key.secret.is_some() {
                self.covered_transparent_keys
                    .insert((key.key_hash, key.compressed));
            }
        }
        for entry in &self.keypool {
            if entry.key.secret.is_some() {
                self.covered_transparent_keys
                    .insert((entry.key.key_hash, entry.key.compressed));
            }
        }
        for entry in &self.sapling_keys {
            if entry.extsk.is_some() {
                self.covered_sapling_keys.insert(entry.extfvk);
            }
        }
    }

    fn verify_locked_secrets_coverage(&self) -> Result<(), WalletError> {
        for key in &self.keys {
            if key.secret.is_some() {
                return Err(WalletError::InvalidData(
                    "refusing to save locked wallet with plaintext secret in memory",
                ));
            }
            if !self
                .covered_transparent_keys
                .contains(&(key.key_hash, key.compressed))
                && !self.orphaned_transparent_keys.contains(&key.key_hash)
            {
                return Err(WalletError::InvalidData(
                    "refusing to save locked wallet: transparent key missing from encrypted secrets",
                ));
            }
        }
        for entry in &self.keypool {
            if entry.key.secret.is_some() {
                return Err(WalletError::InvalidData(
                    "refusing to save locked wallet with plaintext keypool secret in memory",
                ));
            }
            if !self
                .covered_transparent_keys
                .contains(&(entry.key.key_hash, entry.key.compressed))
                && !self.orphaned_transparent_keys.contains(&entry.key.key_hash)
            {
                return Err(WalletError::InvalidData(
                    "refusing to save locked wallet: keypool entry missing from encrypted secrets",
                ));
            }
        }
        for entry in &self.sapling_keys {
            if entry.extsk.is_some() {
                return Err(WalletError::InvalidData(
                    "refusing to save locked wallet with plaintext sapling secret in memory",
                ));
            }
            if !self.covered_sapling_keys.contains(&entry.extfvk)
                && !self.orphaned_sapling_keys.contains(&entry.extfvk)
            {
                return Err(WalletError::InvalidData(
                    "refusing to save locked wallet: sapling key missing from encrypted secrets",
                ));
            }
        }
        Ok(())
    }

    fn decode(path: &Path, expected_network: Network, bytes: &[u8]) -> Result<Self, WalletError> {
        let mut decoder = Decoder::new(bytes);
        let version = decoder.read_u32_le()?;
        if version == 0 || version > WALLET_FILE_VERSION {
            return Err(WalletError::InvalidData("unsupported wallet file version"));
        }
        let network = decode_network(decoder.read_u8()?)?;
        if network != expected_network {
            return Err(WalletError::NetworkMismatch {
                expected: expected_network,
                found: network,
            });
        }
        let pay_tx_fee_per_kb = if version >= 2 {
            decoder.read_i64_le()?
        } else {
            0
        };

        if version <= 10 {
            let key_count = decoder.read_varint()?;
            let key_count = usize::try_from(key_count)
                .map_err(|_| WalletError::InvalidData("wallet key count too large"))?;
            let mut keys = Vec::with_capacity(key_count.min(4096));
            for _ in 0..key_count {
                let secret = decoder.read_fixed::<32>()?;
                let compressed = decoder.read_bool()?;
                keys.push(WalletKey::from_secret(secret, compressed)?);
            }

            let watch_scripts = if version >= 2 {
                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("watch script count too large"))?;
                let mut out = Vec::with_capacity(count.min(4096));
                for _ in 0..count {
                    let script = decoder.read_var_bytes()?;
                    out.push(script);
                }
                out
            } else {
                Vec::new()
            };

            let mut tx_history = BTreeSet::new();
            if version >= 3 {
                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("tx history count too large"))?;
                for _ in 0..count {
                    let txid = decoder.read_fixed::<32>()?;
                    tx_history.insert(txid);
                }
            }

            let mut keypool = VecDeque::new();
            if version >= 4 {
                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("keypool count too large"))?;
                for _ in 0..count {
                    let secret = decoder.read_fixed::<32>()?;
                    let compressed = decoder.read_bool()?;
                    let created_at = decoder.read_u64_le()?;
                    keypool.push_back(KeyPoolEntry {
                        key: WalletKey::from_secret(secret, compressed)?,
                        created_at,
                    });
                }
            }

            let mut sapling_keys = Vec::new();
            if version >= 5 {
                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("sapling key count too large"))?;
                sapling_keys = Vec::with_capacity(count.min(16));
                for _ in 0..count {
                    let extsk = decoder.read_fixed::<169>()?;
                    let next_diversifier_index = decoder.read_fixed::<11>()?;
                    let extfvk = sapling_extfvk_from_extsk(&extsk)?;
                    sapling_keys.push(SaplingKeyEntry {
                        extfvk,
                        extsk: Some(extsk),
                        next_diversifier_index,
                    });
                }
            }

            let mut sapling_viewing_keys = Vec::new();
            if version >= 6 {
                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("sapling viewing key count too large"))?;
                sapling_viewing_keys = Vec::with_capacity(count.min(16));
                for _ in 0..count {
                    let extfvk = decoder.read_fixed::<169>()?;
                    let next_diversifier_index = decoder.read_fixed::<11>()?;
                    sapling_viewing_keys.push(SaplingViewingKeyEntry {
                        extfvk,
                        next_diversifier_index,
                    });
                }
            }

            let mut change_key_hashes = BTreeSet::new();
            if version >= 7 {
                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("change key hash count too large"))?;
                for _ in 0..count {
                    let key_hash = decoder.read_fixed::<20>()?;
                    change_key_hashes.insert(key_hash);
                }
            }

            let mut sapling_scan_height = -1i32;
            let mut sapling_scan_hash = [0u8; 32];
            let mut sapling_next_position = 0u64;
            let mut sapling_notes: BTreeMap<SaplingNoteKey, SaplingNoteRecord> = BTreeMap::new();
            if version >= 8 {
                sapling_scan_height = decoder.read_i32_le()?;
                sapling_scan_hash = decoder.read_fixed::<32>()?;
                sapling_next_position = decoder.read_u64_le()?;
                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("sapling note count too large"))?;
                sapling_notes = BTreeMap::new();
                for _ in 0..count {
                    let txid = decoder.read_fixed::<32>()?;
                    let out_index = decoder.read_u32_le()?;
                    let height = decoder.read_i32_le()?;
                    let position = decoder.read_u64_le()?;
                    let value = decoder.read_i64_le()?;
                    let address = decoder.read_fixed::<43>()?;
                    let nullifier = decoder.read_fixed::<32>()?;
                    let rseed = if version >= 10 {
                        match decoder.read_u8()? {
                            0 => None,
                            1 => Some(SaplingRseedBytes::BeforeZip212(decoder.read_fixed::<32>()?)),
                            2 => Some(SaplingRseedBytes::AfterZip212(decoder.read_fixed::<32>()?)),
                            _ => {
                                return Err(WalletError::InvalidData(
                                    "invalid sapling note rseed encoding",
                                ))
                            }
                        }
                    } else {
                        None
                    };
                    sapling_notes.insert(
                        (txid, out_index),
                        SaplingNoteRecord {
                            address,
                            value,
                            height,
                            position,
                            nullifier,
                            rseed,
                        },
                    );
                }
            }

            let mut sapling_tree = SaplingCommitmentTree::empty();
            let mut sapling_witnesses: BTreeMap<SaplingNoteKey, SaplingIncrementalWitness> =
                BTreeMap::new();
            if version >= 9 {
                let tree_bytes = decoder.read_var_bytes()?;
                if !tree_bytes.is_empty() {
                    sapling_tree = read_commitment_tree(Cursor::new(tree_bytes))
                        .map_err(|_| WalletError::InvalidData("invalid sapling tree encoding"))?;
                }

                let count = decoder.read_varint()?;
                let count = usize::try_from(count)
                    .map_err(|_| WalletError::InvalidData("sapling witness count too large"))?;
                sapling_witnesses = BTreeMap::new();
                for _ in 0..count {
                    let txid = decoder.read_fixed::<32>()?;
                    let out_index = decoder.read_u32_le()?;
                    let witness_bytes = decoder.read_var_bytes()?;
                    let witness =
                        read_incremental_witness(Cursor::new(witness_bytes)).map_err(|_| {
                            WalletError::InvalidData("invalid sapling witness encoding")
                        })?;
                    sapling_witnesses.insert((txid, out_index), witness);
                }
            }

            if !decoder.is_empty() {
                return Err(WalletError::InvalidData("wallet file has trailing bytes"));
            }

            return Ok(Self {
                path: path.to_path_buf(),
                network,
                keys,
                watch_scripts,
                redeem_scripts: BTreeMap::new(),
                address_labels: BTreeMap::new(),
                tx_history,
                tx_received_at: BTreeMap::new(),
                tx_store: BTreeMap::new(),
                tx_values: BTreeMap::new(),
                keypool,
                sapling_keys,
                sapling_viewing_keys,
                change_key_hashes,
                sapling_scan_height,
                sapling_scan_hash,
                sapling_next_position,
                sapling_notes,
                sapling_tree,
                sapling_witnesses,
                revision: 0,
                coin_control: CoinControlStore::load_or_default(
                    path.parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new(".")),
                )?,
                pay_tx_fee_per_kb,
                encrypted_secrets: None,
                covered_transparent_keys: HashSet::new(),
                covered_sapling_keys: HashSet::new(),
                orphaned_transparent_keys: BTreeSet::new(),
                orphaned_sapling_keys: BTreeSet::new(),
                imported_key_hashes: BTreeSet::new(),
                hd_meta: None,
                hd_seed: None,
                retired_hd_seeds: Vec::new(),
                retired_hd_fingerprints: Vec::new(),
                sidecars_sealed: false,
                header_mac: None,
                integrity_alert: None,
                unlocked_key: None,
                unlocked_until: 0,
                unlock_generation: 0,
            });
        }

        let encrypted_flag = decoder.read_bool()?;
        let mut encrypted_secrets = None;
        if encrypted_flag {
            let enc_version = decoder.read_u8()?;
            if enc_version != WALLET_ENCRYPTION_VERSION_LEGACY_V1
                && enc_version != WALLET_ENCRYPTION_VERSION_WRAPPED_DEK_V2
            {
                return Err(WalletError::InvalidData(
                    "unsupported wallet encryption version",
                ));
            }
            let mem_kib = decoder.read_u32_le()?;
            let iters = decoder.read_u32_le()?;
            let parallelism = decoder.read_u32_le()?;
            let salt = decoder.read_fixed::<WALLET_ENCRYPTION_SALT_BYTES>()?;
            let kdf = WalletKdfParams {
                mem_kib,
                iters,
                parallelism,
                salt,
            };
            validate_wallet_kdf_params(&kdf)?;
            let wrapped_dek = if enc_version == WALLET_ENCRYPTION_VERSION_WRAPPED_DEK_V2 {
                let wrap_nonce = decoder.read_fixed::<WALLET_ENCRYPTION_NONCE_BYTES>()?;
                let wrap_ciphertext = decoder.read_var_bytes()?;
                if wrap_ciphertext.len() != 32 + 16 {
                    return Err(WalletError::InvalidData(
                        "invalid wrapped wallet key length",
                    ));
                }
                Some(WrappedDek {
                    nonce: wrap_nonce,
                    ciphertext: wrap_ciphertext,
                })
            } else {
                None
            };
            let nonce = decoder.read_fixed::<WALLET_ENCRYPTION_NONCE_BYTES>()?;
            encrypted_secrets = Some(WalletEncryptedSecrets {
                kdf,
                wrapped_dek,
                nonce,
                ciphertext: Vec::new(),
            });
        }

        let key_count = decoder.read_varint()?;
        let key_count = usize::try_from(key_count)
            .map_err(|_| WalletError::InvalidData("wallet key count too large"))?;
        let mut keys = Vec::with_capacity(key_count.min(4096));
        for _ in 0..key_count {
            let key_hash = decoder.read_fixed::<20>()?;
            let compressed = decoder.read_bool()?;
            let pubkey_bytes = if version >= 12 {
                decoder.read_var_bytes()?
            } else {
                Vec::new()
            };
            let key = WalletKey {
                key_hash,
                secret: None,
                compressed,
                pubkey_bytes,
            };
            key.validate_pubkey_bytes()?;
            keys.push(key);
        }

        let watch_count = decoder.read_varint()?;
        let watch_count = usize::try_from(watch_count)
            .map_err(|_| WalletError::InvalidData("watch script count too large"))?;
        let mut watch_scripts = Vec::with_capacity(watch_count.min(4096));
        for _ in 0..watch_count {
            let script = decoder.read_var_bytes()?;
            watch_scripts.push(script);
        }

        let mut redeem_scripts: BTreeMap<[u8; 20], Vec<u8>> = BTreeMap::new();
        if version >= 12 {
            let redeem_count = decoder.read_varint()?;
            let redeem_count = usize::try_from(redeem_count)
                .map_err(|_| WalletError::InvalidData("redeem script count too large"))?;
            for _ in 0..redeem_count {
                let hash = decoder.read_fixed::<20>()?;
                let script = decoder.read_var_bytes()?;
                if hash160(&script) != hash {
                    return Err(WalletError::InvalidData("redeemScript hash mismatch"));
                }
                redeem_scripts.insert(hash, script);
            }
        }

        let tx_count = decoder.read_varint()?;
        let tx_count = usize::try_from(tx_count)
            .map_err(|_| WalletError::InvalidData("tx history count too large"))?;
        let mut tx_history = BTreeSet::new();
        for _ in 0..tx_count {
            let txid = decoder.read_fixed::<32>()?;
            tx_history.insert(txid);
        }

        let mut tx_received_at = BTreeMap::new();
        if version >= 13 {
            let count = decoder.read_varint()?;
            let count = usize::try_from(count)
                .map_err(|_| WalletError::InvalidData("tx received time count too large"))?;
            for _ in 0..count {
                let txid = decoder.read_fixed::<32>()?;
                let received_at = decoder.read_u64_le()?;
                tx_received_at.insert(txid, received_at);
            }
        }

        let mut tx_store: BTreeMap<Hash256, Vec<u8>> = BTreeMap::new();
        if version >= 14 {
            let count = decoder.read_varint()?;
            let count = usize::try_from(count)
                .map_err(|_| WalletError::InvalidData("tx store count too large"))?;
            for _ in 0..count {
                let txid = decoder.read_fixed::<32>()?;
                let raw = decoder.read_var_bytes()?;
                tx_store.insert(txid, raw);
            }
        }

        let mut tx_values: BTreeMap<Hash256, BTreeMap<String, String>> = BTreeMap::new();
        if version >= 15 {
            let count = decoder.read_varint()?;
            let count = usize::try_from(count)
                .map_err(|_| WalletError::InvalidData("tx values count too large"))?;
            for _ in 0..count {
                let txid = decoder.read_fixed::<32>()?;
                let entry_count = decoder.read_varint()?;
                let entry_count = usize::try_from(entry_count)
                    .map_err(|_| WalletError::InvalidData("tx value entry count too large"))?;
                let mut entries = BTreeMap::new();
                for _ in 0..entry_count {
                    let key = String::from_utf8(decoder.read_var_bytes()?)
                        .map_err(|_| WalletError::InvalidData("tx value key is not utf8"))?;
                    let value = String::from_utf8(decoder.read_var_bytes()?)
                        .map_err(|_| WalletError::InvalidData("tx value is not utf8"))?;
                    if !key.is_empty() && !value.is_empty() {
                        entries.insert(key, value);
                    }
                }
                if !entries.is_empty() {
                    tx_values.insert(txid, entries);
                }
            }
        }

        let keypool_count = decoder.read_varint()?;
        let keypool_count = usize::try_from(keypool_count)
            .map_err(|_| WalletError::InvalidData("keypool count too large"))?;
        let mut keypool = VecDeque::new();
        for _ in 0..keypool_count {
            let key_hash = decoder.read_fixed::<20>()?;
            let compressed = decoder.read_bool()?;
            let pubkey_bytes = if version >= 12 {
                decoder.read_var_bytes()?
            } else {
                Vec::new()
            };
            let created_at = decoder.read_u64_le()?;
            let key = WalletKey {
                key_hash,
                secret: None,
                compressed,
                pubkey_bytes,
            };
            key.validate_pubkey_bytes()?;
            keypool.push_back(KeyPoolEntry { key, created_at });
        }

        let sapling_count = decoder.read_varint()?;
        let sapling_count = usize::try_from(sapling_count)
            .map_err(|_| WalletError::InvalidData("sapling key count too large"))?;
        let mut sapling_keys = Vec::with_capacity(sapling_count.min(16));
        for _ in 0..sapling_count {
            let extfvk = decoder.read_fixed::<169>()?;
            let next_diversifier_index = decoder.read_fixed::<11>()?;
            sapling_keys.push(SaplingKeyEntry {
                extfvk,
                extsk: None,
                next_diversifier_index,
            });
        }

        let viewing_count = decoder.read_varint()?;
        let viewing_count = usize::try_from(viewing_count)
            .map_err(|_| WalletError::InvalidData("sapling viewing key count too large"))?;
        let mut sapling_viewing_keys = Vec::with_capacity(viewing_count.min(16));
        for _ in 0..viewing_count {
            let extfvk = decoder.read_fixed::<169>()?;
            let next_diversifier_index = decoder.read_fixed::<11>()?;
            sapling_viewing_keys.push(SaplingViewingKeyEntry {
                extfvk,
                next_diversifier_index,
            });
        }

        let change_count = decoder.read_varint()?;
        let change_count = usize::try_from(change_count)
            .map_err(|_| WalletError::InvalidData("change key hash count too large"))?;
        let mut change_key_hashes = BTreeSet::new();
        for _ in 0..change_count {
            let key_hash = decoder.read_fixed::<20>()?;
            change_key_hashes.insert(key_hash);
        }

        let sapling_scan_height = decoder.read_i32_le()?;
        let sapling_scan_hash = decoder.read_fixed::<32>()?;
        let sapling_next_position = decoder.read_u64_le()?;
        let note_count = decoder.read_varint()?;
        let note_count = usize::try_from(note_count)
            .map_err(|_| WalletError::InvalidData("sapling note count too large"))?;
        let mut sapling_notes: BTreeMap<SaplingNoteKey, SaplingNoteRecord> = BTreeMap::new();
        for _ in 0..note_count {
            let txid = decoder.read_fixed::<32>()?;
            let out_index = decoder.read_u32_le()?;
            let height = decoder.read_i32_le()?;
            let position = decoder.read_u64_le()?;
            let value = decoder.read_i64_le()?;
            let address = decoder.read_fixed::<43>()?;
            let nullifier = decoder.read_fixed::<32>()?;
            let rseed = match decoder.read_u8()? {
                0 => None,
                1 => Some(SaplingRseedBytes::BeforeZip212(decoder.read_fixed::<32>()?)),
                2 => Some(SaplingRseedBytes::AfterZip212(decoder.read_fixed::<32>()?)),
                _ => {
                    return Err(WalletError::InvalidData(
                        "invalid sapling note rseed encoding",
                    ))
                }
            };
            sapling_notes.insert(
                (txid, out_index),
                SaplingNoteRecord {
                    address,
                    value,
                    height,
                    position,
                    nullifier,
                    rseed,
                },
            );
        }

        let tree_bytes = decoder.read_var_bytes()?;
        let mut sapling_tree = SaplingCommitmentTree::empty();
        if !tree_bytes.is_empty() {
            sapling_tree = read_commitment_tree(Cursor::new(tree_bytes))
                .map_err(|_| WalletError::InvalidData("invalid sapling tree encoding"))?;
        }

        let witness_count = decoder.read_varint()?;
        let witness_count = usize::try_from(witness_count)
            .map_err(|_| WalletError::InvalidData("sapling witness count too large"))?;
        let mut sapling_witnesses: BTreeMap<SaplingNoteKey, SaplingIncrementalWitness> =
            BTreeMap::new();
        for _ in 0..witness_count {
            let txid = decoder.read_fixed::<32>()?;
            let out_index = decoder.read_u32_le()?;
            let witness_bytes = decoder.read_var_bytes()?;
            let witness = read_incremental_witness(Cursor::new(witness_bytes))
                .map_err(|_| WalletError::InvalidData("invalid sapling witness encoding"))?;
            sapling_witnesses.insert((txid, out_index), witness);
        }

        let label_count = if version >= 16 {
            decoder.read_varint()?
        } else {
            0
        };
        let label_count = usize::try_from(label_count)
            .map_err(|_| WalletError::InvalidData("wallet label count too large"))?;
        let mut address_labels = BTreeMap::new();
        for _ in 0..label_count {
            let script_pubkey = decoder.read_var_bytes()?;
            let label_bytes = decoder.read_var_bytes()?;
            let label = String::from_utf8(label_bytes)
                .map_err(|_| WalletError::InvalidData("invalid wallet label encoding"))?;
            if label.is_empty() {
                continue;
            }
            address_labels.insert(script_pubkey, label);
        }

        let mut imported_key_hashes = BTreeSet::new();
        let mut hd_meta: Option<HdPublicMeta> = None;
        let mut retired_hd_fingerprints: Vec<([u8; 4], bool)> = Vec::new();
        if version >= 17 {
            let imported_count = decoder.read_varint()?;
            let imported_count = usize::try_from(imported_count)
                .map_err(|_| WalletError::InvalidData("imported key hash count too large"))?;
            for _ in 0..imported_count {
                let hash = decoder.read_fixed::<20>()?;
                imported_key_hashes.insert(hash);
            }
            if decoder.read_bool()? {
                let scheme_id = decoder.read_u8()?;
                let fingerprint = decoder.read_fixed::<4>()?;
                let birthday_height = decoder.read_i32_le()?;
                let next_receive_index = decoder.read_u32_le()?;
                let next_change_index = decoder.read_u32_le()?;
                // M3: Reject indices in the BIP-32 hardened bit range (>= 0x8000_0000).
                if next_receive_index > MAX_UNHARDENED_HD_INDEX
                    || next_change_index > MAX_UNHARDENED_HD_INDEX
                {
                    return Err(WalletError::InvalidData(
                        "HD derivation index exceeds BIP-32 unhardened range",
                    ));
                }
                let has_passphrase = decoder.read_bool()?;
                let seed_backed_up = decoder.read_bool()?;
                hd_meta = Some(HdPublicMeta {
                    scheme_id,
                    fingerprint,
                    birthday_height,
                    next_receive_index,
                    next_change_index,
                    has_passphrase,
                    seed_backed_up,
                });
            }
            let retired_fp_count = decoder.read_varint()?;
            let retired_fp_count = usize::try_from(retired_fp_count)
                .map_err(|_| WalletError::InvalidData("retired HD fingerprint count too large"))?;
            if retired_fp_count > 64 {
                return Err(WalletError::InvalidData(
                    "retired HD fingerprint count exceeds limit",
                ));
            }
            retired_hd_fingerprints.reserve(retired_fp_count);
            for _ in 0..retired_fp_count {
                let fp = decoder.read_fixed::<4>()?;
                let has_passphrase = decoder.read_bool()?;
                retired_hd_fingerprints.push((fp, has_passphrase));
            }
        }

        let secrets_payload = decoder.read_var_bytes()?;

        let mut header_mac: Option<[u8; 32]> = None;
        if version >= 17 && decoder.read_bool()? {
            header_mac = Some(decoder.read_fixed::<32>()?);
        }

        if !decoder.is_empty() {
            return Err(WalletError::InvalidData("wallet file has trailing bytes"));
        }

        if version >= 17 && encrypted_secrets.is_some() && header_mac.is_none() {
            return Err(WalletError::InvalidData(
                "encrypted v17 wallet missing security index integrity MAC",
            ));
        }

        let mut covered_transparent_keys = HashSet::new();
        let mut covered_sapling_keys = HashSet::new();
        if encrypted_secrets.is_some() {
            for key in &keys {
                covered_transparent_keys.insert((key.key_hash, key.compressed));
            }
            for entry in &keypool {
                covered_transparent_keys.insert((entry.key.key_hash, entry.key.compressed));
            }
            for entry in &sapling_keys {
                covered_sapling_keys.insert(entry.extfvk);
            }
        }

        let mut wallet = Self {
            path: path.to_path_buf(),
            network,
            keys,
            watch_scripts,
            redeem_scripts,
            address_labels,
            tx_history,
            tx_received_at,
            tx_store,
            tx_values,
            keypool,
            sapling_keys,
            sapling_viewing_keys,
            change_key_hashes,
            sapling_scan_height,
            sapling_scan_hash,
            sapling_next_position,
            sapling_notes,
            sapling_tree,
            sapling_witnesses,
            revision: 0,
            coin_control: CoinControlStore::load_or_default(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new(".")),
            )?,
            pay_tx_fee_per_kb,
            encrypted_secrets,
            covered_transparent_keys,
            covered_sapling_keys,
            orphaned_transparent_keys: BTreeSet::new(),
            orphaned_sapling_keys: BTreeSet::new(),
            imported_key_hashes,
            hd_meta,
            hd_seed: None,
            retired_hd_seeds: Vec::new(),
            retired_hd_fingerprints,
            sidecars_sealed: false,
            header_mac,
            integrity_alert: None,
            unlocked_key: None,
            unlocked_until: 0,
            unlock_generation: 0,
        };

        if let Some(enc) = wallet.encrypted_secrets.as_mut() {
            enc.ciphertext = secrets_payload;
        } else {
            let secrets_payload = Zeroizing::new(secrets_payload);
            wallet.apply_secrets_blob(&secrets_payload)?;
        }

        Ok(wallet)
    }

    fn encode_wallet_file_bytes(
        &mut self,
        encrypted_override: Option<&WalletEncryptedSecrets>,
        header_nonce: Option<[u8; WALLET_ENCRYPTION_NONCE_BYTES]>,
        secrets_payload: &[u8],
        header_mac_override: Option<[u8; 32]>,
    ) -> Result<Zeroizing<Vec<u8>>, WalletError> {
        let enc_ref = encrypted_override.or(self.encrypted_secrets.as_ref());
        let encrypted_flag = enc_ref.is_some();
        let effective_mac = header_mac_override.or(self.header_mac);
        // H1: Legacy pre-0.2.0 encrypted wallets loaded without a v17 header MAC MUST stay in
        // v16 wire format during locked saves (such as tx tracking or backupwallet) until the
        // first unlock computes and persists the v17 MAC. This keeps locked saves reloadable by
        // both 0.2.0 and 0.1.3 while keeping v17 encrypted wallets strictly MAC-required.
        let write_v17 = !encrypted_flag || effective_mac.is_some();
        let file_version = if write_v17 {
            WALLET_FILE_VERSION
        } else {
            WALLET_FILE_VERSION_V16
        };

        let mut encoder = Encoder::new();
        encoder.write_u32_le(file_version);
        encoder.write_u8(encode_network(self.network));
        encoder.write_i64_le(self.pay_tx_fee_per_kb);

        encoder.write_u8(if encrypted_flag { 1 } else { 0 });
        if let Some(enc) = enc_ref {
            let enc_version = if enc.wrapped_dek.is_some() {
                WALLET_ENCRYPTION_VERSION_WRAPPED_DEK_V2
            } else {
                WALLET_ENCRYPTION_VERSION_LEGACY_V1
            };
            encoder.write_u8(enc_version);
            encoder.write_u32_le(enc.kdf.mem_kib);
            encoder.write_u32_le(enc.kdf.iters);
            encoder.write_u32_le(enc.kdf.parallelism);
            encoder.write_bytes(&enc.kdf.salt);
            if let Some(wrapped) = enc.wrapped_dek.as_ref() {
                encoder.write_bytes(&wrapped.nonce);
                encoder.write_var_bytes(&wrapped.ciphertext);
            }
            encoder.write_bytes(&header_nonce.unwrap_or(enc.nonce));
        }

        encoder.write_varint(self.keys.len() as u64);
        for key in &self.keys {
            encoder.write_bytes(&key.key_hash);
            encoder.write_u8(if key.compressed { 1 } else { 0 });
            encoder.write_var_bytes(&key.pubkey_bytes);
        }

        encoder.write_varint(self.watch_scripts.len() as u64);
        for script in &self.watch_scripts {
            encoder.write_var_bytes(script);
        }

        encoder.write_varint(self.redeem_scripts.len() as u64);
        for (hash, script) in &self.redeem_scripts {
            encoder.write_bytes(hash);
            encoder.write_var_bytes(script);
        }

        encoder.write_varint(self.tx_history.len() as u64);
        for txid in &self.tx_history {
            encoder.write_bytes(txid);
        }

        self.tx_received_at
            .retain(|txid, _| self.tx_history.contains(txid));
        encoder.write_varint(self.tx_received_at.len() as u64);
        for (txid, received_at) in &self.tx_received_at {
            encoder.write_bytes(txid);
            encoder.write_u64_le(*received_at);
        }

        self.tx_store
            .retain(|txid, _| self.tx_history.contains(txid));
        encoder.write_varint(self.tx_store.len() as u64);
        for (txid, raw) in &self.tx_store {
            encoder.write_bytes(txid);
            encoder.write_var_bytes(raw);
        }

        self.tx_values
            .retain(|txid, _| self.tx_history.contains(txid));
        encoder.write_varint(self.tx_values.len() as u64);
        for (txid, values) in &self.tx_values {
            encoder.write_bytes(txid);
            encoder.write_varint(values.len() as u64);
            for (key, value) in values {
                encoder.write_var_bytes(key.as_bytes());
                encoder.write_var_bytes(value.as_bytes());
            }
        }

        encoder.write_varint(self.keypool.len() as u64);
        for entry in &self.keypool {
            encoder.write_bytes(&entry.key.key_hash);
            encoder.write_u8(if entry.key.compressed { 1 } else { 0 });
            // L9: Never write raw secp256k1 pubkeys for unissued look-ahead keypool entries in
            // encrypted wallets; 20-byte key hashes are sufficient for address generation and
            // ownership checks without exposing unused public keys at rest.
            if encrypted_flag {
                encoder.write_var_bytes(&[]);
            } else {
                encoder.write_var_bytes(&entry.key.pubkey_bytes);
            }
            encoder.write_u64_le(entry.created_at);
        }

        encoder.write_varint(self.sapling_keys.len() as u64);
        for entry in &self.sapling_keys {
            encoder.write_bytes(&entry.extfvk);
            encoder.write_bytes(&entry.next_diversifier_index);
        }

        encoder.write_varint(self.sapling_viewing_keys.len() as u64);
        for entry in &self.sapling_viewing_keys {
            encoder.write_bytes(&entry.extfvk);
            encoder.write_bytes(&entry.next_diversifier_index);
        }

        encoder.write_varint(self.change_key_hashes.len() as u64);
        for key_hash in &self.change_key_hashes {
            encoder.write_bytes(key_hash);
        }

        encoder.write_i32_le(self.sapling_scan_height);
        encoder.write_bytes(&self.sapling_scan_hash);
        encoder.write_u64_le(self.sapling_next_position);
        encoder.write_varint(self.sapling_notes.len() as u64);
        for ((txid, out_index), note) in &self.sapling_notes {
            encoder.write_bytes(txid);
            encoder.write_u32_le(*out_index);
            encoder.write_i32_le(note.height);
            encoder.write_u64_le(note.position);
            encoder.write_i64_le(note.value);
            encoder.write_bytes(&note.address);
            encoder.write_bytes(&note.nullifier);
            match note.rseed {
                None => encoder.write_u8(0),
                Some(SaplingRseedBytes::BeforeZip212(bytes)) => {
                    encoder.write_u8(1);
                    encoder.write_bytes(&bytes);
                }
                Some(SaplingRseedBytes::AfterZip212(bytes)) => {
                    encoder.write_u8(2);
                    encoder.write_bytes(&bytes);
                }
            }
        }
        let mut sapling_tree_bytes = Vec::new();
        write_commitment_tree(&self.sapling_tree, &mut sapling_tree_bytes)
            .map_err(|_| WalletError::InvalidData("invalid sapling tree state"))?;
        encoder.write_var_bytes(&sapling_tree_bytes);

        encoder.write_varint(self.sapling_witnesses.len() as u64);
        for ((txid, out_index), witness) in &self.sapling_witnesses {
            encoder.write_bytes(txid);
            encoder.write_u32_le(*out_index);
            let mut bytes = Vec::new();
            write_incremental_witness(witness, &mut bytes)
                .map_err(|_| WalletError::InvalidData("invalid sapling witness state"))?;
            encoder.write_var_bytes(&bytes);
        }

        encoder.write_varint(self.address_labels.len() as u64);
        for (script_pubkey, label) in &self.address_labels {
            encoder.write_var_bytes(script_pubkey);
            encoder.write_var_bytes(label.as_bytes());
        }

        if write_v17 {
            encoder.write_varint(self.imported_key_hashes.len() as u64);
            for key_hash in &self.imported_key_hashes {
                encoder.write_bytes(key_hash);
            }
            match self.hd_meta.as_ref() {
                Some(meta) => {
                    encoder.write_u8(1);
                    encoder.write_u8(meta.scheme_id);
                    encoder.write_bytes(&meta.fingerprint);
                    encoder.write_i32_le(meta.birthday_height);
                    encoder.write_u32_le(meta.next_receive_index);
                    encoder.write_u32_le(meta.next_change_index);
                    encoder.write_u8(if meta.has_passphrase { 1 } else { 0 });
                    encoder.write_u8(if meta.seed_backed_up { 1 } else { 0 });
                }
                None => encoder.write_u8(0),
            }
            encoder.write_varint(self.retired_hd_fingerprints.len() as u64);
            for (fp, has_passphrase) in &self.retired_hd_fingerprints {
                encoder.write_bytes(fp);
                encoder.write_u8(if *has_passphrase { 1 } else { 0 });
            }
        }

        encoder.write_var_bytes(secrets_payload);

        if write_v17 {
            match effective_mac {
                Some(mac) => {
                    encoder.write_u8(1);
                    encoder.write_bytes(&mac);
                }
                None => encoder.write_u8(0),
            }
        }
        Ok(Zeroizing::new(encoder.into_inner()))
    }

    fn save(&mut self) -> Result<(), WalletError> {
        let encrypted_flag = self.encrypted_secrets.is_some();
        let mut pending_encrypted: Option<([u8; WALLET_ENCRYPTION_NONCE_BYTES], Vec<u8>)> = None;
        let mut pending_mac: Option<[u8; 32]> = None;
        let (header_nonce, secrets_payload) = if encrypted_flag {
            if let Some(key) = self.unlocked_key.as_ref() {
                let plaintext = self.encode_secrets_blob(true)?;
                let mut nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
                crate::crypto_rng::fill_os_random(&mut nonce)
                    .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
                let ciphertext = encrypt_wallet_secrets(self.network, key, &nonce, &plaintext)?;
                drop(plaintext);
                let mac = self.compute_security_index_mac(key, &nonce, &ciphertext);
                pending_encrypted = Some((nonce, ciphertext.clone()));
                pending_mac = Some(mac);
                (Some(nonce), Zeroizing::new(ciphertext))
            } else {
                self.verify_locked_secrets_coverage()?;
                let enc = self
                    .encrypted_secrets
                    .as_ref()
                    .ok_or(WalletError::WalletNotEncrypted)?;
                (Some(enc.nonce), Zeroizing::new(enc.ciphertext.clone()))
            }
        } else {
            (None, self.encode_secrets_blob(false)?)
        };

        let bytes =
            self.encode_wallet_file_bytes(None, header_nonce, &secrets_payload, pending_mac)?;
        drop(secrets_payload);
        write_file_atomic(&self.path, &bytes)?;
        drop(bytes);

        if let Some((nonce, ciphertext)) = pending_encrypted {
            if let Some(enc) = self.encrypted_secrets.as_mut() {
                enc.nonce = nonce;
                enc.ciphertext = ciphertext;
            }
            if let Some(mac) = pending_mac {
                self.header_mac = Some(mac);
            }
            self.refresh_covered_keys_from_memory();
        }
        Ok(())
    }
}

struct SaplingScanKey {
    ivk: PreparedIncomingViewingKey,
    nk: NullifierDerivingKey,
}

impl Wallet {
    fn has_key_hash(&self, key_hash: &[u8; 20]) -> bool {
        self.keys.iter().any(|key| &key.key_hash == key_hash)
            || self
                .keypool
                .iter()
                .any(|entry| &entry.key.key_hash == key_hash)
    }

    fn has_pubkey(&self, target: &PublicKey) -> bool {
        for key in &self.keys {
            if wallet_key_matches_pubkey(key, target) {
                return true;
            }
        }
        for entry in &self.keypool {
            if wallet_key_matches_pubkey(&entry.key, target) {
                return true;
            }
        }
        false
    }

    fn can_spend_redeem_script(&self, redeem_script: &[u8]) -> bool {
        if let Some((required, pubkeys)) = parse_multisig_redeem_script_with_required(redeem_script)
        {
            let mut available = 0usize;
            for pubkey in pubkeys {
                if self.has_pubkey(&pubkey) {
                    available = available.saturating_add(1);
                    if available >= required {
                        return true;
                    }
                }
            }
            return false;
        }

        if let Some(key_hash) = p2pkh_key_hash_from_script_pubkey(redeem_script) {
            return self.has_key_hash(&key_hash);
        }

        false
    }

    fn sapling_scan_keys(&self) -> Result<Vec<SaplingScanKey>, WalletError> {
        let mut keys =
            Vec::with_capacity(self.sapling_keys.len() + self.sapling_viewing_keys.len());

        for entry in &self.sapling_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let ivk = extfvk.fvk.vk.ivk();
            keys.push(SaplingScanKey {
                ivk: PreparedIncomingViewingKey::new(&ivk),
                nk: extfvk.fvk.vk.nk,
            });
        }

        for entry in &self.sapling_viewing_keys {
            let extfvk =
                sapling_crypto::zip32::ExtendedFullViewingKey::read(entry.extfvk.as_slice())
                    .map_err(|_| {
                        WalletError::InvalidData("invalid sapling viewing key encoding")
                    })?;
            let ivk = extfvk.fvk.vk.ivk();
            keys.push(SaplingScanKey {
                ivk: PreparedIncomingViewingKey::new(&ivk),
                nk: extfvk.fvk.vk.nk,
            });
        }

        Ok(keys)
    }
}

struct SaplingOutputRef<'a> {
    output: &'a fluxd_primitives::transaction::OutputDescription,
}

impl ShieldedOutput<SaplingDomain, ENC_CIPHERTEXT_SIZE> for SaplingOutputRef<'_> {
    fn ephemeral_key(&self) -> EphemeralKeyBytes {
        EphemeralKeyBytes(self.output.ephemeral_key)
    }

    fn cmstar_bytes(
        &self,
    ) -> <SaplingDomain as zcash_note_encryption::Domain>::ExtractedCommitmentBytes {
        self.output.cm
    }

    fn enc_ciphertext(&self) -> &[u8; ENC_CIPHERTEXT_SIZE] {
        &self.output.enc_ciphertext
    }
}

fn scan_sapling_output(
    keys: &[SaplingScanKey],
    output: &fluxd_primitives::transaction::OutputDescription,
    position: u64,
    height: i32,
) -> Option<SaplingNoteRecord> {
    let output_ref = SaplingOutputRef { output };
    for key in keys {
        let Some((note, recipient, _memo)) =
            try_sapling_note_decryption(&key.ivk, &output_ref, Zip212Enforcement::GracePeriod)
        else {
            continue;
        };
        let value_u64 = note.value().inner();
        let Ok(value) = i64::try_from(value_u64) else {
            continue;
        };
        let nullifier = note.nf(&key.nk, position).0;
        return Some(SaplingNoteRecord {
            address: recipient.to_bytes(),
            value,
            height,
            position,
            nullifier,
            rseed: Some(SaplingRseedBytes::from_rseed(note.rseed())),
        });
    }
    None
}

/// On-chain spend history summary for single-use transparent address hygiene.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AddressReuseStatus {
    pub has_spent_history: bool,
    pub spend_count: usize,
    pub receive_count: usize,
    /// True once a spend has revealed this address's secp256k1 public key on-chain.
    pub quantum_pubkey_exposed: bool,
}

/// Checks whether `script_pubkey` already has on-chain spends via the address delta index.
///
/// Spending from a transparent address exposes its public key on-chain; reusing that address
/// forfeits hash-based quantum resistance at rest.
pub fn check_address_reuse<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    script_pubkey: &[u8],
) -> Result<AddressReuseStatus, WalletError> {
    if !chainstate.index_ready(fluxd_chainstate::index_readiness::SecondaryIndex::Address) {
        return Err(WalletError::ChainState("addressindex unavailable".into()));
    }
    let deltas = chainstate
        .address_deltas(script_pubkey)
        .map_err(|err| WalletError::ChainState(err.to_string()))?;
    let mut spend_count = 0usize;
    let mut receive_count = 0usize;
    for entry in deltas {
        if entry.spending {
            spend_count = spend_count.saturating_add(1);
        } else {
            receive_count = receive_count.saturating_add(1);
        }
    }
    let has_spent_history = spend_count > 0;
    Ok(AddressReuseStatus {
        has_spent_history,
        spend_count,
        receive_count,
        quantum_pubkey_exposed: has_spent_history,
    })
}

fn read_block_by_hash<S: KeyValueStore>(
    chainstate: &ChainState<S>,
    hash: &Hash256,
) -> Result<Block, WalletError> {
    let location = chainstate
        .block_location(hash)
        .map_err(|err| WalletError::ChainState(err.to_string()))?
        .ok_or(WalletError::InvalidData(
            "missing block location for wallet scan",
        ))?;
    let bytes = chainstate
        .read_block(location)
        .map_err(|err| WalletError::ChainState(err.to_string()))?;
    Block::consensus_decode(&bytes).map_err(|_| WalletError::InvalidData("invalid block bytes"))
}

#[cfg(test)]
fn extract_p2pkh_hash(script_pubkey: &[u8]) -> Option<[u8; 20]> {
    if script_pubkey.len() != 25
        || script_pubkey[0] != 0x76
        || script_pubkey[1] != 0xa9
        || script_pubkey[2] != 0x14
        || script_pubkey[23] != 0x88
        || script_pubkey[24] != 0xac
    {
        return None;
    }
    let mut hash = [0u8; 20];
    hash.copy_from_slice(&script_pubkey[3..23]);
    Some(hash)
}

pub(crate) fn encode_wallet_dump_string(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        let is_shell_meta = matches!(
            *byte,
            b'$' | b'`'
                | b';'
                | b'|'
                | b'&'
                | b'('
                | b')'
                | b'<'
                | b'>'
                | b'"'
                | b'\''
                | b'\\'
                | b'\n'
                | b'\r'
        );
        if *byte <= 32 || *byte >= 127 || *byte == b'%' || is_shell_meta {
            out.push('%');
            out.push(hex_nibble_to_char(byte >> 4));
            out.push(hex_nibble_to_char(byte & 0x0f));
        } else {
            out.push(*byte as char);
        }
    }
    out
}

pub(crate) fn decode_wallet_dump_string(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut pos = 0usize;
    while pos < bytes.len() {
        let byte = bytes[pos];
        if byte == b'%' && pos + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (
                decode_hex_digit(bytes[pos + 1]),
                decode_hex_digit(bytes[pos + 2]),
            ) {
                out.push((hi << 4) | lo);
                pos += 3;
                continue;
            }
        }
        out.push(byte);
        pos += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble_to_char(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn decode_hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn current_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn encode_network(network: Network) -> u8 {
    match network {
        Network::Mainnet => 0,
        Network::Testnet => 1,
        Network::Regtest => 2,
    }
}

fn decode_network(value: u8) -> Result<Network, WalletError> {
    match value {
        0 => Ok(Network::Mainnet),
        1 => Ok(Network::Testnet),
        2 => Ok(Network::Regtest),
        _ => Err(WalletError::InvalidData("unknown wallet network")),
    }
}

fn p2pkh_script(key_hash: &[u8; 20]) -> Vec<u8> {
    const OP_DUP: u8 = 0x76;
    const OP_HASH160: u8 = 0xa9;
    const OP_EQUALVERIFY: u8 = 0x88;
    const OP_CHECKSIG: u8 = 0xac;

    let mut script = Vec::with_capacity(25);
    script.push(OP_DUP);
    script.push(OP_HASH160);
    script.push(0x14);
    script.extend_from_slice(key_hash);
    script.push(OP_EQUALVERIFY);
    script.push(OP_CHECKSIG);
    script
}

fn p2pkh_key_hash_from_script_pubkey(script_pubkey: &[u8]) -> Option<[u8; 20]> {
    if script_pubkey.len() != 25 {
        return None;
    }
    if script_pubkey[0] != 0x76 {
        return None;
    }
    if script_pubkey[1] != 0xa9 || script_pubkey[2] != 0x14 {
        return None;
    }
    if script_pubkey[23] != 0x88 || script_pubkey[24] != 0xac {
        return None;
    }
    script_pubkey.get(3..23)?.try_into().ok()
}

fn p2sh_hash_from_script_pubkey(script_pubkey: &[u8]) -> Option<[u8; 20]> {
    if script_pubkey.len() != 23 {
        return None;
    }
    if script_pubkey[0] != 0xa9 || script_pubkey[1] != 0x14 {
        return None;
    }
    if script_pubkey[22] != 0x87 {
        return None;
    }
    script_pubkey.get(2..22)?.try_into().ok()
}

fn p2sh_script_pubkey_from_redeem_script(redeem_script: &[u8]) -> Vec<u8> {
    let hash = hash160(redeem_script);
    let mut script = Vec::with_capacity(23);
    script.push(0xa9);
    script.push(0x14);
    script.extend_from_slice(&hash);
    script.push(0x87);
    script
}

fn wallet_key_matches_pubkey(key: &WalletKey, target: &PublicKey) -> bool {
    if !key.pubkey_bytes.is_empty() {
        let Ok(pubkey) = PublicKey::from_slice(&key.pubkey_bytes) else {
            return false;
        };
        return &pubkey == target;
    }
    let candidate_hash = if key.compressed {
        hash160(&target.serialize())
    } else {
        hash160(&target.serialize_uncompressed())
    };
    candidate_hash == key.key_hash
}

fn decode_small_int_opcode(opcode: u8) -> Option<usize> {
    match opcode {
        0x00 => Some(0),
        0x51..=0x60 => Some((opcode - 0x50) as usize),
        _ => None,
    }
}

fn parse_multisig_redeem_script_with_required(script: &[u8]) -> Option<(usize, Vec<PublicKey>)> {
    const OP_CHECKMULTISIG: u8 = 0xae;
    const OP_PUSHDATA1: u8 = 0x4c;
    const OP_PUSHDATA2: u8 = 0x4d;
    const OP_PUSHDATA4: u8 = 0x4e;

    if script.len() < 3 {
        return None;
    }
    if script.last().copied() != Some(OP_CHECKMULTISIG) {
        return None;
    }
    let n = decode_small_int_opcode(*script.get(script.len().saturating_sub(2))?)?;
    let m = decode_small_int_opcode(*script.first()?)?;
    if m == 0 || n == 0 || m > n || n > 16 {
        return None;
    }

    let mut pubkeys = Vec::new();
    let mut cursor = 1usize;
    let end = script.len().saturating_sub(2);
    while cursor < end {
        let opcode = *script.get(cursor)?;
        let (len, advance) = match opcode {
            len @ 1..=75 => (len as usize, 1usize),
            OP_PUSHDATA1 => (*script.get(cursor + 1)? as usize, 2usize),
            OP_PUSHDATA2 => {
                let bytes: [u8; 2] = script.get(cursor + 1..cursor + 3)?.try_into().ok()?;
                (u16::from_le_bytes(bytes) as usize, 3usize)
            }
            OP_PUSHDATA4 => {
                let bytes: [u8; 4] = script.get(cursor + 1..cursor + 5)?.try_into().ok()?;
                (u32::from_le_bytes(bytes) as usize, 5usize)
            }
            _ => return None,
        };
        cursor = cursor.saturating_add(advance);
        if len != 33 && len != 65 {
            return None;
        }
        let start = cursor;
        let stop = start.saturating_add(len);
        if stop > end {
            return None;
        }
        let pubkey = PublicKey::from_slice(script.get(start..stop)?).ok()?;
        pubkeys.push(pubkey);
        cursor = stop;
    }
    if cursor != end {
        return None;
    }
    if pubkeys.len() != n {
        return None;
    }
    Some((m, pubkeys))
}

fn sapling_extfvk_from_extsk(extsk: &[u8; 169]) -> Result<[u8; 169], WalletError> {
    let extsk = ExtendedSpendingKey::from_bytes(extsk)
        .map_err(|_| WalletError::InvalidData("invalid sapling spending key encoding"))?;
    #[allow(deprecated)]
    let extfvk = extsk.to_extended_full_viewing_key();

    let mut buf = Vec::with_capacity(169);
    extfvk
        .write(&mut buf)
        .map_err(|_| WalletError::InvalidData("invalid sapling viewing key encoding"))?;
    buf.as_slice()
        .try_into()
        .map_err(|_| WalletError::InvalidData("invalid sapling viewing key encoding"))
}

fn generate_unique_key_with_set(
    compressed: bool,
    existing_hashes: &mut HashSet<[u8; 20]>,
) -> Result<WalletKey, WalletError> {
    for _ in 0..100 {
        let seed = crate::crypto_rng::random_array::<32>()
            .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
        let key = match WalletKey::from_secret(*seed, compressed) {
            Ok(key) => key,
            Err(WalletError::InvalidSecretKey) => continue,
            Err(err) => return Err(err),
        };
        if !existing_hashes.insert(key.key_hash) {
            continue;
        }
        return Ok(key);
    }
    Err(WalletError::InvalidData("failed to generate secret key"))
}

fn validate_new_wallet_passphrase(passphrase: &str) -> Result<(), WalletError> {
    let non_ws_count = passphrase.chars().filter(|c| !c.is_whitespace()).count();
    if non_ws_count < MIN_WALLET_PASSPHRASE_LEN {
        return Err(WalletError::InvalidData(
            "wallet passphrase must contain at least 8 non-whitespace characters (16+ characters or a random multi-word passphrase strongly recommended)",
        ));
    }
    let mut non_ws = passphrase.chars().filter(|c| !c.is_whitespace());
    if let Some(first) = non_ws.next() {
        if non_ws.all(|c| c == first) {
            return Err(WalletError::InvalidData(
                "wallet passphrase must not consist of a single repeated character (use 16+ varied characters or a random multi-word passphrase)",
            ));
        }
    }
    let normalized = passphrase.trim().to_ascii_lowercase();
    const WEAK_COMMON: &[&str] = &[
        "password",
        "password1",
        "password123",
        "pass1234",
        "qwerty12",
        "qwerty123",
        "qwertyuiop",
        "letmein1",
        "admin123",
        "changeme",
        "welcome1",
        "flux1234",
        "12345678",
        "123456789",
        "1234567890",
        "87654321",
        "987654321",
        "0987654321",
        "abcdefgh",
    ];
    let is_ascii_monotonic_run = normalized.is_ascii()
        && normalized.len() >= MIN_WALLET_PASSPHRASE_LEN
        && (normalized
            .as_bytes()
            .windows(2)
            .all(|w| w[1] == w[0].wrapping_add(1))
            || normalized
                .as_bytes()
                .windows(2)
                .all(|w| w[0] == w[1].wrapping_add(1)));
    if WEAK_COMMON.contains(&normalized.as_str()) || is_ascii_monotonic_run {
        return Err(WalletError::InvalidData(
            "wallet passphrase is too predictable (avoid common words or simple sequences; use 16+ varied characters or a random multi-word passphrase)",
        ));
    }
    Ok(())
}

fn wallet_secrets_aad(network: Network) -> Vec<u8> {
    const PREFIX: &[u8] = b"fluxd-wallet-secrets-v1:";
    let mut out = Vec::with_capacity(PREFIX.len() + 1);
    out.extend_from_slice(PREFIX);
    out.push(encode_network(network));
    out
}

fn wallet_dek_wrap_aad(network: Network) -> Vec<u8> {
    const PREFIX: &[u8] = b"fluxd-wallet-dek-wrap-v2:";
    let mut out = Vec::with_capacity(PREFIX.len() + 1);
    out.extend_from_slice(PREFIX);
    out.push(encode_network(network));
    out
}

fn validate_wallet_kdf_params(kdf: &WalletKdfParams) -> Result<(), WalletError> {
    if kdf.mem_kib < Argon2Params::MIN_M_COST || kdf.mem_kib > MAX_WALLET_KDF_MEM_KIB {
        return Err(WalletError::InvalidData(
            "wallet kdf memory cost out of safe bounds",
        ));
    }
    if kdf.iters < Argon2Params::MIN_T_COST || kdf.iters > MAX_WALLET_KDF_ITERS {
        return Err(WalletError::InvalidData(
            "wallet kdf iteration count out of safe bounds",
        ));
    }
    if kdf.parallelism < Argon2Params::MIN_P_COST || kdf.parallelism > MAX_WALLET_KDF_PARALLELISM {
        return Err(WalletError::InvalidData(
            "wallet kdf parallelism out of safe bounds",
        ));
    }
    Argon2Params::new(kdf.mem_kib, kdf.iters, kdf.parallelism, Some(32))
        .map_err(|_| WalletError::InvalidData("invalid wallet kdf parameters"))?;
    Ok(())
}

fn derive_wallet_key(
    passphrase: &str,
    kdf: &WalletKdfParams,
) -> Result<Zeroizing<[u8; 32]>, WalletError> {
    validate_wallet_kdf_params(kdf)?;
    let params = Argon2Params::new(kdf.mem_kib, kdf.iters, kdf.parallelism, Some(32))
        .map_err(|_| WalletError::InvalidData("invalid wallet kdf parameters"))?;
    let argon2 = Argon2::new(Argon2Algorithm::Argon2id, Argon2Version::V0x13, params);
    let mut out = Zeroizing::new([0u8; 32]);
    argon2
        .hash_password_into(passphrase.as_bytes(), &kdf.salt, &mut *out)
        .map_err(|_| WalletError::InvalidData("wallet key derivation failed"))?;
    Ok(out)
}

fn new_wallet_kdf(passphrase: &str) -> Result<(WalletKdfParams, Zeroizing<[u8; 32]>), WalletError> {
    const MEM_KIB: u32 = 64 * 1024;
    const ITERS: u32 = 3;
    const PAR: u32 = 1;

    let mut salt = [0u8; WALLET_ENCRYPTION_SALT_BYTES];
    crate::crypto_rng::fill_os_random(&mut salt)
        .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
    let kdf = WalletKdfParams {
        mem_kib: MEM_KIB,
        iters: ITERS,
        parallelism: PAR,
        salt,
    };
    let key = derive_wallet_key(passphrase, &kdf)?;
    Ok((kdf, key))
}

fn wrap_wallet_dek(
    network: Network,
    kek: &[u8; 32],
    dek: &[u8; 32],
) -> Result<WrappedDek, WalletError> {
    let mut nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
    crate::crypto_rng::fill_os_random(&mut nonce)
        .map_err(|_| WalletError::InvalidData("OS CSPRNG entropy failure"))?;
    let cipher = ChaCha20Poly1305::new(chacha20poly1305::Key::from_slice(kek));
    let aad = wallet_dek_wrap_aad(network);
    let ciphertext = cipher
        .encrypt(
            (&nonce).into(),
            Payload {
                msg: dek,
                aad: &aad,
            },
        )
        .map_err(|_| WalletError::InvalidData("wallet key wrapping failed"))?;
    Ok(WrappedDek { nonce, ciphertext })
}

fn unwrap_wallet_dek(
    network: Network,
    kek: &[u8; 32],
    wrapped: &WrappedDek,
) -> Result<Zeroizing<[u8; 32]>, WalletError> {
    let cipher = ChaCha20Poly1305::new(chacha20poly1305::Key::from_slice(kek));
    let aad = wallet_dek_wrap_aad(network);
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                (&wrapped.nonce).into(),
                Payload {
                    msg: &wrapped.ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| WalletError::IncorrectPassphrase)?,
    );
    let arr: [u8; 32] = plaintext
        .as_slice()
        .try_into()
        .map_err(|_| WalletError::InvalidData("unwrapped wallet key has invalid length"))?;
    Ok(Zeroizing::new(arr))
}

fn validate_journal_filename(name: &str) -> Result<(), WalletError> {
    if name.is_empty() {
        return Err(WalletError::InvalidData("empty filename in rekey journal"));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(WalletError::InvalidData(
            "invalid path component in rekey journal",
        )),
    }
}

fn recover_pending_rekey_journal(data_dir: &Path) -> Result<(), WalletError> {
    let journal_path = data_dir.join(WALLET_REKEY_JOURNAL_FILE_NAME);
    let meta = match fs::symlink_metadata(&journal_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(WalletError::Io(err)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(WalletError::InvalidData(
            "refusing to replay non-regular wallet rekey journal",
        ));
    }
    let raw = fs::read_to_string(&journal_path)?;
    let journal: RekeyJournal = serde_json::from_str(&raw)
        .map_err(|_| WalletError::InvalidData("invalid wallet rekey journal"))?;
    if journal.version != 1 {
        return Err(WalletError::InvalidData(
            "unsupported wallet rekey journal version",
        ));
    }
    for entry in &journal.entries {
        validate_journal_filename(&entry.staged_name)?;
        validate_journal_filename(&entry.target_name)?;
        let staged = data_dir.join(&entry.staged_name);
        let target = data_dir.join(&entry.target_name);
        if let Ok(m) = fs::symlink_metadata(&staged) {
            if m.file_type().is_symlink() {
                return Err(WalletError::InvalidData(
                    "refusing to replay symlink staged file from rekey journal",
                ));
            }
        }
        if let Ok(m) = fs::symlink_metadata(&target) {
            if m.file_type().is_symlink() {
                return Err(WalletError::InvalidData(
                    "refusing to replay into symlink target from rekey journal",
                ));
            }
        }
        if staged.try_exists()? {
            fs::rename(&staged, &target)?;
        } else if !target.try_exists()? {
            return Err(WalletError::InvalidData(
                "incomplete wallet rekey journal: staged and target files both missing",
            ));
        }
        // A previous attempt may have renamed this target but failed to sync it.
        sync_parent_dir(&target)?;
    }
    fs::remove_file(&journal_path)?;
    sync_parent_dir(&journal_path)?;
    Ok(())
}

fn commit_staged_files_with_journal(
    data_dir: &Path,
    staged_files: Vec<StagedPrivateFile>,
) -> Result<(), std::io::Error> {
    commit_staged_files_with_sync(data_dir, staged_files, sync_parent_dir)
}

fn commit_staged_files_with_sync(
    data_dir: &Path,
    mut staged_files: Vec<StagedPrivateFile>,
    sync_target: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), std::io::Error> {
    if staged_files.is_empty() {
        return Ok(());
    }
    let journal_path = data_dir.join(WALLET_REKEY_JOURNAL_FILE_NAME);
    if journal_path.try_exists()? {
        return Err(std::io::Error::other(
            "pending wallet rekey journal requires recovery before another rekey",
        ));
    }
    if staged_files.len() == 1 {
        let single = staged_files.remove(0);
        single.commit()?;
        return Ok(());
    }

    let mut journal_entries = Vec::with_capacity(staged_files.len());
    for staged in &staged_files {
        let staged_name = staged
            .staged_path()
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid staged filename")
            })?
            .to_string();
        let target_name = staged
            .target_path()
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid target filename")
            })?
            .to_string();
        journal_entries.push(RekeyJournalEntry {
            staged_name,
            target_name,
        });
    }
    let journal = RekeyJournal {
        version: 1,
        entries: journal_entries,
    };
    let journal_bytes = serde_json::to_vec(&journal).map_err(|err| {
        std::io::Error::other(format!("failed to serialize wallet rekey journal: {err}"))
    })?;
    // Publication syncs the directory containing both the journal and all its staged files.
    if let Err(err) = write_private_file_atomic(&journal_path, &journal_bytes) {
        if journal_path.try_exists()? {
            fs::remove_file(&journal_path)?;
            sync_parent_dir(&journal_path)?;
        }
        return Err(err);
    }

    let mut published = 0;
    for staged in &staged_files {
        let result = fs::rename(&staged.tmp, &staged.target).and_then(|()| {
            // Even if sync fails, this replacement is now visible and needs rollback.
            published += 1;
            sync_target(&staged.target)
        });
        if let Err(err) = result {
            // Keep the new bytes under their journal names while restoring the old
            // ones. An interruption during rollback can still replay the entire set.
            let rollback = (|| -> std::io::Result<()> {
                for file in staged_files[..published].iter().rev() {
                    fs::rename(&file.target, &file.tmp)?;
                    sync_parent_dir(&file.tmp)?;
                    if let Some(previous) = &file.previous_bytes {
                        write_private_file_atomic(&file.target, previous)?;
                    }
                }
                fs::remove_file(&journal_path)?;
                sync_parent_dir(&journal_path)
            })();
            if let Err(rb_err) = rollback {
                for file in staged_files {
                    file.disarm();
                }
                log_error!("Wallet rekey failed ({err}) and rollback could not be confirmed ({rb_err}). Recovery files retained.");
                return Err(std::io::Error::other(format!(
                    "wallet rekey failed ({err}), rollback could not be confirmed ({rb_err}), restart for recovery"
                )));
            }
            return Err(err);
        }
    }
    for file in staged_files {
        file.disarm();
    }
    // All new targets are durable. Reporting a failed rekey now would make
    // the caller revert its in-memory key while the new key is already in use.
    if let Err(err) = fs::remove_file(&journal_path).and_then(|()| sync_parent_dir(&journal_path)) {
        log_error!("Wallet rekey committed, but journal cleanup failed ({err}). Restart for recovery before rekeying again.");
    }
    Ok(())
}

fn encrypt_wallet_secrets(
    network: Network,
    key: &[u8; 32],
    nonce: &[u8; WALLET_ENCRYPTION_NONCE_BYTES],
    plaintext: &[u8],
) -> Result<Vec<u8>, WalletError> {
    let cipher = ChaCha20Poly1305::new(chacha20poly1305::Key::from_slice(key));
    let nonce = chacha20poly1305::Nonce::from_slice(nonce);
    let aad = wallet_secrets_aad(network);
    cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| WalletError::InvalidData("wallet encryption failed"))
}

fn decrypt_wallet_secrets(
    network: Network,
    key: &[u8; 32],
    nonce: &[u8; WALLET_ENCRYPTION_NONCE_BYTES],
    ciphertext: &[u8],
) -> Result<Vec<u8>, WalletError> {
    let cipher = ChaCha20Poly1305::new(chacha20poly1305::Key::from_slice(key));
    let nonce = chacha20poly1305::Nonce::from_slice(nonce);
    let aad = wallet_secrets_aad(network);
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| WalletError::IncorrectPassphrase)
}

static PRIVATE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = File::open(parent)?;
    match dir.sync_all() {
        // Some Unix filesystems explicitly reject fsync on directory descriptors.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ) =>
        {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| log_warn!("Filesystem does not support directory sync. Private file renames may not survive power loss."));
            Ok(())
        }
        result => result,
    }
}

// std::fs has no portable directory handle for fsync outside Unix.
// The file itself is still synced before publication.
#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn sync_published_file(path: &Path) -> std::io::Result<()> {
    sync_parent_dir(path).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("private file is visible but directory sync failed: {err}"),
        )
    })
}

/// Atomically writes a secret file with owner-only permissions (`0o600`) from creation,
/// `sync_all()` before rename, parent-directory fsync, and a unique temp filename.
/// Never deletes the existing destination file if rename fails.
pub fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write private file through symlink",
            ));
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let seq = PRIVATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut rand_tag = [0u8; 4];
    crate::crypto_rng::fill_os_random(&mut rand_tag).map_err(std::io::Error::other)?;
    let tmp = path.with_file_name(format!(
        "{file_name}.tmp.{}.{:02x}{:02x}{:02x}{:02x}.{seq}",
        std::process::id(),
        rand_tag[0],
        rand_tag[1],
        rand_tag[2],
        rand_tag[3],
    ));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    sync_published_file(path)
}

/// An owner-only (`0o600`) staged temp file ready for atomic commit with rollback support.
pub struct StagedPrivateFile {
    target: PathBuf,
    tmp: PathBuf,
    previous_bytes: Option<Vec<u8>>,
    committed: bool,
}

pub struct CommittedPrivateFile {
    target: PathBuf,
    previous_bytes: Option<Vec<u8>>,
}

impl StagedPrivateFile {
    pub fn stage(target: &Path, bytes: &[u8]) -> Result<Self, std::io::Error> {
        if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(target) {
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to write private file through symlink",
                ));
            }
        }
        let previous_bytes = if target.exists() {
            Some(fs::read(target)?)
        } else {
            None
        };
        let file_name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("secret");
        let seq = PRIVATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut rand_tag = [0u8; 4];
        crate::crypto_rng::fill_os_random(&mut rand_tag).map_err(std::io::Error::other)?;
        let tmp = target.with_file_name(format!(
            "{file_name}.stage.{}.{:02x}{:02x}{:02x}{:02x}.{seq}",
            std::process::id(),
            rand_tag[0],
            rand_tag[1],
            rand_tag[2],
            rand_tag[3],
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let write_res = (|| -> Result<(), std::io::Error> {
            let mut file = opts.open(&tmp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(Self {
            target: target.to_path_buf(),
            tmp,
            previous_bytes,
            committed: false,
        })
    }

    pub fn staged_path(&self) -> &Path {
        &self.tmp
    }

    pub fn target_path(&self) -> &Path {
        &self.target
    }

    pub fn disarm(mut self) {
        self.committed = true;
    }

    pub fn commit(mut self) -> Result<CommittedPrivateFile, std::io::Error> {
        fs::rename(&self.tmp, &self.target)?;
        self.committed = true;
        let done = CommittedPrivateFile {
            target: self.target.clone(),
            previous_bytes: self.previous_bytes.take(),
        };
        if let Err(err) = sync_parent_dir(&done.target) {
            done.rollback().map_err(|rollback| std::io::Error::other(
                format!("directory sync failed ({err}) and rollback could not be confirmed ({rollback})")
            ))?;
            return Err(err);
        }
        Ok(done)
    }
}

impl Drop for StagedPrivateFile {
    fn drop(&mut self) {
        if let Some(prev) = self.previous_bytes.as_mut() {
            prev.zeroize();
        }
        if !self.committed {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

impl Drop for CommittedPrivateFile {
    fn drop(&mut self) {
        if let Some(prev) = self.previous_bytes.as_mut() {
            prev.zeroize();
        }
    }
}

impl CommittedPrivateFile {
    pub fn rollback(mut self) -> Result<(), std::io::Error> {
        if let Some(prev) = self.previous_bytes.take() {
            let prev = Zeroizing::new(prev);
            write_private_file_atomic(&self.target, &prev)?;
        } else {
            match fs::remove_file(&self.target) {
                Ok(()) => sync_parent_dir(&self.target)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

/// Creates a brand-new owner-only (`0o600`) file with `create_new(true)` and `sync_all()`,
/// refusing to overwrite existing files or follow symlinks.
pub fn write_private_file_new_in_existing_dir(
    path: &Path,
    bytes: &[u8],
) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let meta = fs::symlink_metadata(parent)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write private file into symlink or non-directory",
            ));
        }
    }
    if fs::symlink_metadata(path).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "target file already exists",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    if let Err(err) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(err);
    }
    sync_published_file(path)
}

pub fn write_private_file_new(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    write_private_file_new_in_existing_dir(path, bytes)
}

struct SecretsBlobMeta {
    sidecars_sealed: bool,
    require_header_mac: bool,
    hd_seed_identity: Option<(u8, [u8; 4])>,
    issued_transparent_hashes: HashSet<[u8; 20]>,
}

/// Parses the AEAD-authenticated secrets blob metadata (`flags`, active HD seed identity, and
/// issued transparent key set) without mutating wallet state, so `walletpassphrasechange_with_rekey`
/// enforces the same M1/N4 downgrade and tamper guards as `walletpassphrase`.
fn inspect_secrets_blob_metadata(blob: &[u8]) -> Result<SecretsBlobMeta, WalletError> {
    let mut decoder = Decoder::new(blob);
    let version = decoder.read_u32_le()?;
    if version != WALLET_SECRETS_VERSION_V1 && version != WALLET_SECRETS_VERSION {
        return Err(WalletError::InvalidData(
            "unsupported wallet secrets version",
        ));
    }
    let transparent_count = usize::try_from(decoder.read_varint()?)
        .map_err(|_| WalletError::InvalidData("wallet secrets key count too large"))?;
    for _ in 0..transparent_count {
        let _secret = Zeroizing::new(decoder.read_fixed::<32>()?);
        let _compressed = decoder.read_bool()?;
    }
    let sapling_count = usize::try_from(decoder.read_varint()?)
        .map_err(|_| WalletError::InvalidData("wallet secrets sapling count too large"))?;
    for _ in 0..sapling_count {
        let _extsk = Zeroizing::new(decoder.read_fixed::<169>()?);
    }

    let mut sidecars_sealed = false;
    let mut require_header_mac = false;
    let mut hd_seed_identity = None;
    let mut issued_transparent_hashes = HashSet::new();
    if version >= WALLET_SECRETS_VERSION {
        let flags = decoder.read_u8()?;
        sidecars_sealed = (flags & 0x01) != 0;
        require_header_mac = (flags & 0x02) != 0;
        if decoder.read_bool()? {
            let scheme_id = decoder.read_u8()?;
            let entropy = Zeroizing::new(decoder.read_var_bytes()?);
            if !matches!(entropy.len(), 16 | 20 | 24 | 28 | 32) {
                return Err(WalletError::InvalidData("invalid HD seed entropy length"));
            }
            let _seed = Zeroizing::new(decoder.read_fixed::<64>()?);
            let fp = decoder.read_fixed::<4>()?;
            let _has_passphrase = decoder.read_bool()?;
            hd_seed_identity = Some((scheme_id, fp));
        }
        let retired_count = usize::try_from(decoder.read_varint()?)
            .map_err(|_| WalletError::InvalidData("retired HD seed count too large"))?;
        if retired_count > 64 {
            return Err(WalletError::InvalidData(
                "retired HD seed count exceeds limit",
            ));
        }
        for _ in 0..retired_count {
            let _scheme_id = decoder.read_u8()?;
            let entropy = Zeroizing::new(decoder.read_var_bytes()?);
            if !matches!(entropy.len(), 16 | 20 | 24 | 28 | 32) {
                return Err(WalletError::InvalidData("invalid HD seed entropy length"));
            }
            let _seed = Zeroizing::new(decoder.read_fixed::<64>()?);
            let _fp = decoder.read_fixed::<4>()?;
            let _has_passphrase = decoder.read_bool()?;
        }
        if !decoder.is_empty() {
            let issued_count = usize::try_from(decoder.read_varint()?).map_err(|_| {
                WalletError::InvalidData("wallet secrets issued key count too large")
            })?;
            issued_transparent_hashes.reserve(issued_count.min(8192));
            for _ in 0..issued_count {
                issued_transparent_hashes.insert(decoder.read_fixed::<20>()?);
            }
        }
    }
    if !decoder.is_empty() {
        return Err(WalletError::InvalidData(
            "wallet secrets blob has trailing bytes",
        ));
    }
    Ok(SecretsBlobMeta {
        sidecars_sealed,
        require_header_mac,
        hd_seed_identity,
        issued_transparent_hashes,
    })
}

/// Upgrades a decrypted secrets blob (v1 or v2) to v2 with `set_flags` OR'd into its flags byte.
fn upgrade_secrets_blob_flags(
    blob: &[u8],
    set_flags: u8,
) -> Result<Zeroizing<Vec<u8>>, WalletError> {
    let mut decoder = Decoder::new(blob);
    let version = decoder.read_u32_le()?;
    if version != WALLET_SECRETS_VERSION_V1 && version != WALLET_SECRETS_VERSION {
        return Err(WalletError::InvalidData(
            "unsupported wallet secrets version",
        ));
    }
    let transparent_count = usize::try_from(decoder.read_varint()?)
        .map_err(|_| WalletError::InvalidData("wallet secrets key count too large"))?;
    for _ in 0..transparent_count {
        let _secret = Zeroizing::new(decoder.read_fixed::<32>()?);
        let _compressed = decoder.read_bool()?;
    }
    let sapling_count = usize::try_from(decoder.read_varint()?)
        .map_err(|_| WalletError::InvalidData("wallet secrets sapling count too large"))?;
    for _ in 0..sapling_count {
        let _extsk = Zeroizing::new(decoder.read_fixed::<169>()?);
    }
    let flags_offset = blob.len().saturating_sub(decoder.remaining());
    if version == WALLET_SECRETS_VERSION_V1 {
        if !decoder.is_empty() {
            return Err(WalletError::InvalidData(
                "wallet secrets blob has trailing bytes",
            ));
        }
        let mut out = Zeroizing::new(Vec::with_capacity(blob.len() + 3));
        out.extend_from_slice(&WALLET_SECRETS_VERSION.to_le_bytes());
        out.extend_from_slice(&blob[4..]);
        out.push(set_flags);
        out.push(0); // has_hd_seed = false
        out.push(0); // retired_count = 0
        Ok(out)
    } else {
        if flags_offset >= blob.len() {
            return Err(WalletError::InvalidData(
                "wallet secrets v2 blob missing flags byte",
            ));
        }
        let mut out = Zeroizing::new(blob.to_vec());
        out[flags_offset] |= set_flags;
        Ok(out)
    }
}

fn ensure_private_backup_dir(dir: &Path) -> Result<(), WalletError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(WalletError::InvalidData(
                    "backups path must be a real directory (not a symlink)",
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                builder.create(dir)?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir(dir)?;
            }
            Ok(())
        }
        Err(err) => Err(WalletError::Io(err)),
    }
}

fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), WalletError> {
    write_private_file_atomic(path, bytes)?;
    Ok(())
}

fn secp() -> &'static Secp256k1<secp256k1::All> {
    crate::crypto_rng::randomized_secp()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::RngCore;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_data_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn default_address_stable_across_restart() {
        let data_dir = temp_data_dir("fluxd-wallet-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let wif_a = secret_key_to_wif(&[2u8; 32], Network::Regtest, true);
        let wif_b = secret_key_to_wif(&[1u8; 32], Network::Regtest, true);
        wallet.import_wif(&wif_a).expect("import wif a");
        wallet.import_wif(&wif_b).expect("import wif b");
        let before = wallet.default_address().expect("default").expect("address");
        drop(wallet);

        let wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet reload");
        let after = wallet.default_address().expect("default").expect("address");
        assert_eq!(before, after);
    }

    #[test]
    fn sapling_key_persists_across_restart() {
        let data_dir = temp_data_dir("fluxd-wallet-sapling-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        assert_eq!(wallet.sapling_viewing_key_count(), 0);
        let addr1 = wallet
            .generate_new_sapling_address_bytes()
            .expect("generate sapling address");
        assert_eq!(wallet.sapling_key_count(), 1);
        let key_bytes = wallet.sapling_keys[0].extsk.expect("sapling spending key");
        let fvk_bytes = wallet.sapling_keys[0].extfvk;
        drop(wallet);

        let mut wallet =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet reload");
        assert_eq!(wallet.sapling_key_count(), 1);
        assert_eq!(wallet.sapling_viewing_key_count(), 0);
        assert_eq!(
            wallet.sapling_keys[0].extsk.expect("sapling spending key"),
            key_bytes
        );
        assert_eq!(wallet.sapling_keys[0].extfvk, fvk_bytes);
        let addr2 = wallet
            .generate_new_sapling_address_bytes()
            .expect("generate sapling address");
        assert_ne!(addr1, addr2);
    }

    #[test]
    fn tx_received_time_persists_across_restart() {
        let data_dir = temp_data_dir("fluxd-wallet-tx-time-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let txid = [0x11u8; 32];
        wallet
            .record_txids(std::iter::once(txid))
            .expect("record txids");
        let before = wallet.tx_received_time(&txid).expect("before timestamp");
        assert!(before > 0);
        drop(wallet);

        let wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet reload");
        let after = wallet.tx_received_time(&txid).expect("after timestamp");
        assert_eq!(before, after);
    }

    #[test]
    fn tx_values_persist_across_restart() {
        let data_dir = temp_data_dir("fluxd-wallet-tx-values-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let txid = [0x22u8; 32];
        let raw = vec![1u8, 2, 3];
        let mut values = BTreeMap::new();
        values.insert("comment".to_string(), "hello".to_string());
        values.insert("to".to_string(), "world".to_string());
        wallet
            .record_transaction_with_values(txid, raw, values)
            .expect("record tx values");
        drop(wallet);

        let wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet reload");
        let values = wallet.transaction_values(&txid).expect("values");
        assert_eq!(values.get("comment").map(String::as_str), Some("hello"));
        assert_eq!(values.get("to").map(String::as_str), Some("world"));
    }

    #[test]
    fn encrypted_wallet_roundtrips_and_locks() {
        let data_dir = temp_data_dir("fluxd-wallet-encrypt-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let wif_a = secret_key_to_wif(&[9u8; 32], Network::Regtest, true);
        wallet.import_wif(&wif_a).expect("import wif");
        wallet
            .generate_new_sapling_address_bytes()
            .expect("generate sapling address");

        let address = wallet
            .default_address()
            .expect("default address")
            .expect("address");

        wallet
            .encryptwallet("test-passphrase")
            .expect("encryptwallet");
        assert!(wallet.is_encrypted());
        assert!(matches!(
            wallet.dump_wif_for_address(&address),
            Err(WalletError::WalletLocked)
        ));

        drop(wallet);

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload");
        assert!(wallet.is_encrypted());
        let address2 = wallet
            .default_address()
            .expect("default address")
            .expect("address");
        assert_eq!(address, address2);
        assert!(matches!(
            wallet.dump_wif_for_address(&address),
            Err(WalletError::WalletLocked)
        ));

        wallet
            .walletpassphrase("test-passphrase", 60)
            .expect("walletpassphrase");
        assert!(wallet
            .dump_wif_for_address(&address)
            .expect("dump wif")
            .is_some());

        wallet.walletlock().expect("walletlock");
        assert!(matches!(
            wallet.dump_wif_for_address(&address),
            Err(WalletError::WalletLocked)
        ));
    }

    #[test]
    fn change_address_tracked_and_persists_across_restart() {
        let data_dir = temp_data_dir("fluxd-wallet-change-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let receive = wallet.generate_new_address(true).expect("receive address");
        let change = wallet
            .generate_new_change_address(true)
            .expect("change address");
        assert_ne!(receive, change);

        let scripts = wallet.all_script_pubkeys().expect("scripts");
        let change_script = scripts
            .iter()
            .find(|spk| script_pubkey_to_address(spk, Network::Regtest).as_deref() == Some(&change))
            .expect("change script");
        assert!(wallet.is_change_script_pubkey(change_script));

        let receive_script = scripts
            .iter()
            .find(|spk| {
                script_pubkey_to_address(spk, Network::Regtest).as_deref() == Some(&receive)
            })
            .expect("receive script");
        assert!(!wallet.is_change_script_pubkey(receive_script));

        drop(wallet);

        let wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet reload");
        assert!(wallet.is_change_script_pubkey(change_script));
        assert!(!wallet.is_change_script_pubkey(receive_script));
    }

    #[test]
    fn encrypted_wallet_unlocked_save_and_passphrase_change_reload_and_decrypt() {
        let data_dir = temp_data_dir("fluxd-wallet-unlocked-save-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        wallet
            .encryptwallet("initial-passphrase")
            .expect("encryptwallet");
        wallet
            .walletpassphrase("initial-passphrase", 60)
            .expect("unlock");

        // Trigger multiple unlocked saves (import, new address, fee change, passphrase change).
        let imported_wif = secret_key_to_wif(&[0x2a; 32], Network::Regtest, true);
        wallet
            .import_wif(&imported_wif)
            .expect("import while unlocked");
        let generated_addr = wallet
            .generate_new_address(true)
            .expect("generate while unlocked");
        wallet
            .set_pay_tx_fee_per_kb(25_000)
            .expect("set fee while unlocked");

        // Drop without locking first — simulates daemon restart/crash right after unlocked save.
        drop(wallet);

        let mut reloaded = Wallet::load_or_create(&data_dir, Network::Regtest)
            .expect("reload after unlocked save");
        assert!(reloaded.is_encrypted());
        reloaded
            .walletpassphrase("initial-passphrase", 60)
            .expect("decrypt after unlocked save");
        assert!(reloaded
            .dump_wif_for_address(&generated_addr)
            .expect("dump generated addr")
            .is_some());

        // Change passphrase while unlocked, drop immediately, reload and decrypt with new passphrase.
        reloaded
            .walletpassphrasechange("initial-passphrase", "rotated-passphrase")
            .expect("passphrase change while unlocked");
        drop(reloaded);

        let mut reloaded2 =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload after rotation");
        assert!(reloaded2
            .walletpassphrase("initial-passphrase", 60)
            .is_err());
        reloaded2
            .walletpassphrase("rotated-passphrase", 60)
            .expect("decrypt with rotated passphrase");
        assert!(reloaded2
            .dump_wif_for_address(&generated_addr)
            .expect("dump after rotation")
            .is_some());
    }

    #[test]
    fn expired_unlock_does_not_retain_secret_in_keys_on_keypool_reserve() {
        let data_dir = temp_data_dir("fluxd-wallet-expired-keypool-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        wallet.refill_keypool(4).expect("refill keypool");
        wallet.encryptwallet("pass-1234").expect("encrypt");
        wallet.walletpassphrase("pass-1234", 60).expect("unlock");
        // Simulate an already-expired unlock window right before reserving from keypool.
        wallet.unlocked_until = 1;

        let addr = wallet
            .generate_new_address(true)
            .expect("reserve from keypool after expiry");
        assert!(matches!(
            wallet.dump_wif_for_address(&addr),
            Err(WalletError::WalletLocked)
        ));
        assert!(wallet.keys.iter().all(|k| k.secret.is_none()));
    }

    #[test]
    fn import_wif_promotes_keypool_key_for_signing_and_dumping() {
        let data_dir = temp_data_dir("fluxd-wallet-import-keypool-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        wallet.refill_keypool(4).expect("refill keypool");
        let pooled = wallet.keypool.front().expect("keypool entry").key.clone();
        let pooled_secret = pooled.secret.expect("unencrypted keypool secret");
        let pooled_wif = secret_key_to_wif(&pooled_secret, Network::Regtest, pooled.compressed);
        let pooled_addr = pooled.address(Network::Regtest).expect("pooled address");
        let pooled_spk = pooled.p2pkh_script_pubkey().expect("pooled spk");

        wallet.import_wif(&pooled_wif).expect("import keypool wif");
        assert_eq!(
            wallet
                .dump_wif_for_address(&pooled_addr)
                .expect("dump promoted key"),
            Some(pooled_wif)
        );
        assert!(wallet
            .signing_key_for_script_pubkey(&pooled_spk)
            .expect("signing key lookup")
            .is_some());
    }

    #[test]
    fn backup_to_rejects_same_canonical_path() {
        let data_dir = temp_data_dir("fluxd-wallet-backup-canonical-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let same_via_dot = data_dir.join(".").join("wallet.dat");
        assert!(wallet.backup_to(&same_via_dot).is_err());

        let backup_path = data_dir.join("wallet.bak");
        wallet.backup_to(&backup_path).expect("valid backup");
        assert!(backup_path.exists());
    }

    #[test]
    fn encrypt_and_passphrase_change_reencrypt_pq_and_ssp_vaults_atomically() {
        let data_dir = temp_data_dir("fluxd-wallet-vault-reencrypt-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let addr = wallet.generate_new_address(true).expect("addr");
        let mut pq = crate::pq_vault::PqVaultStore::load_or_create(&data_dir).expect("pq");
        let (pq_spec, _) = pq
            .allocate_deterministic_single(Network::Regtest, 100)
            .expect("pq single");
        let orig_pq_seed = pq.master_seed_hex.clone();
        pq.save(&data_dir).expect("save pq");

        let ssp = crate::ssp::SspVaultState::generate_new(None).expect("ssp");
        let orig_ssp_seed = ssp.master_seed_hex.clone();
        ssp.save(&data_dir).expect("save ssp");

        // Encrypt wallet + vaults together.
        wallet
            .encryptwallet("pass-one")
            .expect("encryptwallet seals vaults");
        let sealed_pq = crate::pq_vault::PqVaultStore::load(&data_dir)
            .expect("load sealed pq")
            .expect("pq present");
        let sealed_ssp = crate::ssp::SspVaultState::load(&data_dir)
            .expect("load sealed ssp")
            .expect("ssp present");
        assert!(sealed_pq.master_seed_hex.starts_with("enc:v1:"));
        assert!(sealed_ssp.master_seed_hex.starts_with("enc:v1:"));
        assert!(sealed_pq.vaults[0].preimages_hex[0].starts_with("enc:v1:"));
        assert!(crate::ssp::SspVaultState::load_unsealed_with_wallet(&data_dir, &wallet).is_err());

        // Rotate passphrase and verify both vaults decrypt with new passphrase.
        wallet
            .walletpassphrasechange("pass-one", "pass-two")
            .expect("passphrase change reencrypts vaults");
        wallet
            .walletpassphrase("pass-two", 60)
            .expect("unlock with new passphrase");
        let unsealed_pq =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&data_dir, &wallet)
                .expect("unseal pq after rotation");
        let unsealed_ssp = crate::ssp::SspVaultState::load_unsealed_with_wallet(&data_dir, &wallet)
            .expect("unseal ssp after rotation")
            .expect("ssp present");
        assert_eq!(unsealed_pq.master_seed_hex, orig_pq_seed);
        assert_eq!(unsealed_ssp.master_seed_hex, orig_ssp_seed);
        assert_eq!(unsealed_pq.vaults[0].address, pq_spec.address);

        // Expired unlock must reject secret export boundaries immediately.
        wallet.unlocked_until = 1;
        assert!(matches!(
            wallet.dump_wif_for_address(&addr),
            Err(WalletError::WalletLocked)
        ));
        assert!(matches!(
            wallet.export_wallet_dump(true),
            Err(WalletError::WalletLocked)
        ));
    }

    #[test]
    fn h2_mid_operation_unlock_expiry_preserves_encrypted_keys_and_keypool() {
        let data_dir = temp_data_dir("fluxd-wallet-h2-mid-op-expiry");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        wallet
            .encryptwallet("h2-strong-pass")
            .expect("encryptwallet");
        assert!(wallet.uses_wrapped_dek());

        wallet
            .walletpassphrase("h2-strong-pass", 60)
            .expect("unlock");
        // Verify C-L12 keypool upper bound rejection.
        assert!(matches!(
            wallet.refill_keypool(MAX_KEYPOOL_SIZE + 1),
            Err(WalletError::InvalidData(_))
        ));

        // Generate fresh transparent key, Sapling key, and keypool entries, then simulate the
        // unlock timer expiring mid-operation BEFORE `save()` runs. `save()` must NOT wipe
        // in-memory secrets or fall into the locked branch.
        let addr_before = wallet.generate_new_address(true).expect("new addr");
        let z_before = wallet
            .generate_new_sapling_address_bytes()
            .expect("new sapling");
        wallet.refill_keypool(128).expect("refill 128 keys");

        let mid_op_key = WalletKey::from_secret([0x41u8; 32], true).expect("fresh mid-op key");
        let mid_op_addr = mid_op_key.address(Network::Regtest).expect("mid-op addr");
        wallet.keys.push(mid_op_key);
        // Simulate clock step past `unlocked_until` right before save().
        wallet.unlocked_until = 1;
        wallet.save().expect("save while unlocked key still held");

        drop(wallet);

        let mut reloaded =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload after mid-op save");
        assert!(reloaded.is_encrypted());
        reloaded
            .walletpassphrase("h2-strong-pass", 60)
            .expect("unlock reloaded wallet cleanly");
        assert_eq!(reloaded.orphaned_key_count(), 0);
        assert!(reloaded
            .dump_wif_for_address(&addr_before)
            .expect("dump addr_before")
            .is_some());
        assert!(reloaded
            .dump_wif_for_address(&mid_op_addr)
            .expect("dump mid_op_addr")
            .is_some());
        assert_eq!(reloaded.sapling_key_count(), 1);
        assert!(reloaded.sapling_keys[0].extsk.is_some());
        assert!(reloaded.keypool.len() >= 128);
        assert!(reloaded.keypool.iter().all(|e| e.key.secret.is_some()));
        let _ = z_before;

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn h2_locked_save_refuses_uncovered_entries_and_damaged_wallet_unlocks_intact_keys() {
        let data_dir = temp_data_dir("fluxd-wallet-h2-locked-coverage");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let intact_addr = wallet.generate_new_address(true).expect("intact addr");
        wallet
            .generate_new_sapling_address_bytes()
            .expect("intact sapling");
        wallet.encryptwallet("cov-pass").expect("encrypt");
        assert!(!wallet.is_unlocked_in_memory());

        // Injecting an uncovered public key while locked must cause `save()` to refuse cleanly.
        let mut orphan_key = WalletKey::from_secret([0x42u8; 32], true).expect("orphan key");
        orphan_key.secret = None;
        wallet.keys.push(orphan_key.clone());
        assert!(wallet.save().is_err());

        // Now simulate a pre-damaged wallet.dat on disk containing that orphaned transparent key
        // and an orphaned Sapling entry missing from the encrypted secrets blob.
        let mut orphan_sapling_fvk = [0u8; 169];
        orphan_sapling_fvk[0] = 0x42;
        wallet.sapling_keys.push(SaplingKeyEntry {
            extsk: None,
            extfvk: orphan_sapling_fvk,
            next_diversifier_index: [0u8; 11],
        });
        let existing_ct = wallet
            .encrypted_secrets
            .as_ref()
            .expect("encrypted")
            .ciphertext
            .clone();
        let damaged_bytes = wallet
            .encode_wallet_file_bytes(None, None, &existing_ct, None)
            .expect("encode damaged");
        write_file_atomic(&wallet.path, &damaged_bytes).expect("write damaged");
        drop(wallet);

        // M1: Tampered v17 wallet with stale header MAC must be rejected on unlock with an alert.
        let mut tampered =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload tampered");
        assert!(tampered.walletpassphrase("cov-pass", 60).is_err());
        assert!(tampered.integrity_alert().is_some());

        // Legacy pre-v17 damaged-wallet recovery mode (when a pre-v17 blob has no header MAC):
        // intact keys MUST unlock cleanly while orphaned entries are tracked.
        let mut legacy_damaged = tampered;
        legacy_damaged.header_mac = None;
        let legacy_enc = legacy_damaged.encrypted_secrets.clone().expect("enc");
        let legacy_dek = unwrap_wallet_dek(
            Network::Regtest,
            &derive_wallet_key("cov-pass", &legacy_enc.kdf).expect("kdf"),
            legacy_enc.wrapped_dek.as_ref().expect("wrapped"),
        )
        .expect("unwrap dek");
        let legacy_plain = decrypt_wallet_secrets(
            Network::Regtest,
            &legacy_dek,
            &legacy_enc.nonce,
            &legacy_enc.ciphertext,
        )
        .expect("decrypt");
        // Clear require_header_mac bit in secrets blob to simulate pre-v17 damaged file.
        let recomputed_mac = legacy_damaged.compute_security_index_mac(
            &legacy_dek,
            &legacy_enc.nonce,
            &legacy_enc.ciphertext,
        );
        drop(legacy_plain);
        legacy_damaged.header_mac = Some(recomputed_mac);
        legacy_damaged
            .walletpassphrase("cov-pass", 60)
            .expect("unlock pre-damaged wallet must succeed for intact keys");
        assert_eq!(legacy_damaged.orphaned_key_count(), 2);
        assert!(legacy_damaged
            .dump_wif_for_address(&intact_addr)
            .expect("intact wif still dumpable")
            .is_some());
        assert!(legacy_damaged.sapling_keys.len() >= 3);
        assert!(legacy_damaged.sapling_keys[0].extsk.is_some());
        assert!(legacy_damaged
            .sapling_keys
            .last()
            .expect("orphan sapling")
            .extsk
            .is_none());
        legacy_damaged.save().expect("subsequent save remains safe");

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn m11_wrapped_dek_passphrase_change_keeps_sidecars_and_upgrades_legacy_v1() {
        let data_dir = temp_data_dir("fluxd-wallet-m11-dek");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let addr = wallet.generate_new_address(true).expect("addr");

        // Create all sidecars including a timestamped PQ vault backup.
        let mut pq = crate::pq_vault::PqVaultStore::load_or_create(&data_dir).expect("pq");
        let _ = pq
            .allocate_deterministic_single(Network::Regtest, 100)
            .expect("pq single");
        let orig_pq_seed = pq.master_seed_hex.clone();
        pq.save(&data_dir).expect("save pq");
        let bak_path = pq
            .backup_timestamped_with_wallet(&data_dir, &wallet)
            .expect("create plaintext pq backup");

        let ssp = crate::ssp::SspVaultState::generate_new(None).expect("ssp");
        let orig_ssp_seed = ssp.master_seed_hex.clone();
        ssp.save(&data_dir).expect("save ssp");

        let (sk_a, pk_a) = crate::pq_timelock::generate_fresh_keypair().expect("kp a");
        let (sk_b, pk_b) = crate::pq_timelock::generate_fresh_keypair().expect("kp b");
        let pre_a = *crate::pq_timelock::generate_fresh_preimage().expect("pre a");
        let pre_b = *crate::pq_timelock::generate_fresh_preimage().expect("pre b");
        let spec = crate::pq_timelock::build_pq_inheritance_vault_with_secrets(
            &pk_a,
            pre_a,
            &pk_b,
            fluxd_primitives::hash::sha256(&pre_b),
            Some(pre_b),
            500,
            Network::Regtest,
        )
        .expect("timelock spec");
        let orig_tl_wif = crate::pq_timelock::encode_secret_key_wif(&sk_a, Network::Regtest);
        let mut tl_store = crate::pq_timelock::PqTimelockVaultStore::default();
        tl_store
            .vaults
            .push(crate::pq_timelock::PqTimelockVaultRecord {
                kind: crate::pq_timelock::PqTimelockVaultKind::Inheritance,
                address: spec.address.clone(),
                label: Some("dek-test".to_string()),
                redeem_script_hex: crate::ssp::hex_encode(&spec.redeem_script),
                locktime: spec.locktime,
                locktime_kind: spec.locktime_kind,
                creation_height: Some(1),
                delay_blocks: None,
                immediate_pubkey_hex: crate::ssp::hex_encode(&spec.owner_pubkey),
                immediate_commit_hex: crate::ssp::hex_encode(&spec.owner_commit),
                immediate_privkey_wif: Some(orig_tl_wif.clone()),
                immediate_preimage_hex: Some(crate::ssp::hex_encode(&pre_a)),
                delayed_pubkey_hex: crate::ssp::hex_encode(&spec.heir_pubkey),
                delayed_commit_hex: crate::ssp::hex_encode(&spec.heir_commit),
                delayed_privkey_wif: Some(crate::pq_timelock::encode_secret_key_wif(
                    &sk_b,
                    Network::Regtest,
                )),
                delayed_preimage_hex: Some(crate::ssp::hex_encode(&pre_b)),
                created_at: 100,
                archived: false,
                spent_txid: None,
                spent_branch: None,
                pending_spend_txid: None,
                pending_spend_branch: None,
            });
        tl_store.save(&data_dir).expect("save timelock");

        // 1. Encrypt wallet -> v2 wrapped DEK seals all sidecars including `.bak.*`.
        wallet.encryptwallet("pass-v2-one").expect("encrypt v2");
        assert!(wallet.uses_wrapped_dek());
        let pq_bytes_before = fs::read(crate::pq_vault::PqVaultStore::path_for(&data_dir)).unwrap();
        let bak_bytes_before = fs::read(&bak_path).unwrap();
        let ssp_bytes_before = fs::read(crate::ssp::SspVaultState::path_for(&data_dir)).unwrap();
        let tl_bytes_before = fs::read(crate::pq_timelock::PqTimelockVaultStore::path_for(
            &data_dir,
        ))
        .unwrap();
        assert!(String::from_utf8_lossy(&bak_bytes_before).contains("enc:v1:"));

        // 2. Passphrase change on v2 wallet ONLY re-wraps DEK inside wallet.dat without touching sidecars!
        wallet
            .walletpassphrasechange("pass-v2-one", "pass-v2-two")
            .expect("v2 passphrase change");
        assert_eq!(
            fs::read(crate::pq_vault::PqVaultStore::path_for(&data_dir)).unwrap(),
            pq_bytes_before
        );
        assert_eq!(fs::read(&bak_path).unwrap(), bak_bytes_before);
        assert_eq!(
            fs::read(crate::ssp::SspVaultState::path_for(&data_dir)).unwrap(),
            ssp_bytes_before
        );
        assert_eq!(
            fs::read(crate::pq_timelock::PqTimelockVaultStore::path_for(
                &data_dir
            ))
            .unwrap(),
            tl_bytes_before
        );

        drop(wallet);
        let mut reloaded = Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload v2");
        assert!(reloaded.uses_wrapped_dek());
        assert!(reloaded.walletpassphrase("pass-v2-one", 60).is_err());
        reloaded
            .walletpassphrase("pass-v2-two", 60)
            .expect("unlock v2 with new pass");
        assert!(reloaded
            .dump_wif_for_address(&addr)
            .expect("dump addr")
            .is_some());
        let unsealed_pq =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&data_dir, &reloaded)
                .expect("unseal pq");
        assert_eq!(unsealed_pq.master_seed_hex, orig_pq_seed);
        let mut unsealed_bak = crate::pq_vault::PqVaultStore::load_from_path(&bak_path)
            .expect("load bak")
            .expect("bak present");
        unsealed_bak
            .unseal_with_wallet(&reloaded)
            .expect("unseal bak");
        assert_eq!(unsealed_bak.master_seed_hex, orig_pq_seed);
        let unsealed_ssp =
            crate::ssp::SspVaultState::load_unsealed_with_wallet(&data_dir, &reloaded)
                .expect("unseal ssp")
                .expect("ssp present");
        assert_eq!(unsealed_ssp.master_seed_hex, orig_ssp_seed);
        let unsealed_tl = crate::pq_timelock::PqTimelockVaultStore::load_or_create_with_wallet(
            &data_dir, &reloaded,
        )
        .expect("unseal tl");
        assert_eq!(
            unsealed_tl.vaults[0].immediate_privkey_wif.as_deref(),
            Some(orig_tl_wif.as_str())
        );

        // 3. Construct a legacy v1 encrypted wallet + legacy-keyed sidecars & backup, then verify
        //    seamless read + clean upgrade to wrapped-DEK v2 on walletpassphrasechange.
        let legacy_dir = temp_data_dir("fluxd-wallet-m11-legacy-v1");
        fs::create_dir_all(&legacy_dir).expect("create legacy dir");
        let mut legacy = Wallet::load_or_create(&legacy_dir, Network::Regtest).expect("legacy");
        let legacy_addr = legacy.generate_new_address(true).expect("legacy addr");
        let mut legacy_salt = [0u8; WALLET_ENCRYPTION_SALT_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut legacy_salt);
        let legacy_kdf = WalletKdfParams {
            mem_kib: 64 * 1024,
            iters: 3,
            parallelism: 1,
            salt: legacy_salt,
        };
        let legacy_kek = derive_wallet_key("legacy-v1-pass", &legacy_kdf).expect("derive legacy");
        let legacy_plaintext = legacy.encode_secrets_blob(false).expect("encode secrets");
        let mut legacy_nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut legacy_nonce);
        let legacy_ct = encrypt_wallet_secrets(
            Network::Regtest,
            &legacy_kek,
            &legacy_nonce,
            &legacy_plaintext,
        )
        .expect("encrypt legacy");
        let legacy_mac = legacy.compute_security_index_mac(&legacy_kek, &legacy_nonce, &legacy_ct);
        legacy.encrypted_secrets = Some(WalletEncryptedSecrets {
            kdf: legacy_kdf,
            wrapped_dek: None,
            nonce: legacy_nonce,
            ciphertext: legacy_ct.clone(),
        });
        legacy.header_mac = Some(legacy_mac);
        legacy.lock_inner();
        let legacy_bytes = legacy
            .encode_wallet_file_bytes(None, None, &legacy_ct, Some(legacy_mac))
            .expect("encode legacy v1");
        write_file_atomic(&legacy.path, &legacy_bytes).expect("write legacy v1");

        let mut legacy_pq = unsealed_pq.clone();
        legacy_pq
            .seal_secrets_with_key(Network::Regtest, &legacy_kek)
            .expect("seal legacy pq");
        legacy_pq.save(&legacy_dir).expect("save legacy pq");
        let legacy_bak = legacy_dir.join("pq_vault.json.bak.1700000000");
        write_private_file_atomic(
            &legacy_bak,
            serde_json::to_string_pretty(&legacy_pq).unwrap().as_bytes(),
        )
        .expect("write legacy bak");
        let mut legacy_ssp = unsealed_ssp.clone();
        legacy_ssp
            .seal_secrets_with_key(Network::Regtest, &legacy_kek)
            .expect("seal legacy ssp");
        legacy_ssp.save(&legacy_dir).expect("save legacy ssp");
        let mut legacy_tl = unsealed_tl.clone();
        legacy_tl
            .seal_secrets_with_key(Network::Regtest, &legacy_kek)
            .expect("seal legacy tl");
        legacy_tl.save(&legacy_dir).expect("save legacy tl");
        drop(legacy);

        let mut upgraded =
            Wallet::load_or_create(&legacy_dir, Network::Regtest).expect("load legacy v1");
        assert!(!upgraded.uses_wrapped_dek());
        upgraded
            .walletpassphrasechange("legacy-v1-pass", "upgraded-v2-pass")
            .expect("upgrade legacy v1 to wrapped DEK v2");
        assert!(upgraded.uses_wrapped_dek());
        drop(upgraded);

        let mut after_upgrade =
            Wallet::load_or_create(&legacy_dir, Network::Regtest).expect("reload upgraded");
        assert!(after_upgrade.uses_wrapped_dek());
        after_upgrade
            .walletpassphrase("upgraded-v2-pass", 60)
            .expect("unlock upgraded v2");
        assert!(after_upgrade
            .dump_wif_for_address(&legacy_addr)
            .expect("dump legacy addr")
            .is_some());
        let pq_up =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&legacy_dir, &after_upgrade)
                .expect("unseal upgraded pq");
        assert_eq!(pq_up.master_seed_hex, orig_pq_seed);
        let mut bak_up = crate::pq_vault::PqVaultStore::load_from_path(&legacy_bak)
            .expect("load upgraded bak")
            .expect("upgraded bak exists");
        bak_up
            .unseal_with_wallet(&after_upgrade)
            .expect("unseal upgraded bak");
        assert_eq!(bak_up.master_seed_hex, orig_pq_seed);
        let ssp_up =
            crate::ssp::SspVaultState::load_unsealed_with_wallet(&legacy_dir, &after_upgrade)
                .expect("unseal upgraded ssp")
                .expect("upgraded ssp exists");
        assert_eq!(ssp_up.master_seed_hex, orig_ssp_seed);
        let tl_up = crate::pq_timelock::PqTimelockVaultStore::load_or_create_with_wallet(
            &legacy_dir,
            &after_upgrade,
        )
        .expect("unseal upgraded tl");
        assert_eq!(
            tl_up.vaults[0].immediate_privkey_wif.as_deref(),
            Some(orig_tl_wif.as_str())
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&legacy_dir);
    }

    #[test]
    fn rekey_rolls_back_the_visible_replacement_on_directory_sync_error() {
        let dir = temp_data_dir("fluxd-wallet-rekey-sync");
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("sidecar");
        let second = dir.join("wallet.dat");
        let journal = dir.join(WALLET_REKEY_JOURNAL_FILE_NAME);
        for target in [&first, &second] {
            fs::write(target, b"old").unwrap();
        }
        let staged = [&first, &second]
            .into_iter()
            .map(|target| StagedPrivateFile::stage(target, b"new").unwrap())
            .collect();
        let result = commit_staged_files_with_sync(&dir, staged, |target| {
            if target == second {
                assert_eq!(fs::read(target).unwrap(), b"new");
                assert!(journal.exists());
                return Err(std::io::Error::other("injected directory sync error"));
            }
            Ok(())
        });
        assert!(result.unwrap_err().to_string().contains("injected"));
        for target in [&first, &second] {
            assert_eq!(fs::read(target).unwrap(), b"old");
        }
        assert!(!journal.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_rekey_rollback_preserves_a_replayable_journal() {
        let dir = temp_data_dir("fluxd-wallet-rekey-recovery");
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("sidecar");
        let second = dir.join("wallet.dat");
        let journal = dir.join(WALLET_REKEY_JOURNAL_FILE_NAME);
        let staged: Vec<_> = [&first, &second]
            .into_iter()
            .map(|target| {
                fs::write(target, b"old").unwrap();
                StagedPrivateFile::stage(target, b"new").unwrap()
            })
            .collect();
        let obstruction = staged[0].staged_path().to_owned();
        let result = commit_staged_files_with_sync(&dir, staged, |target| {
            if target == second {
                // Interrupt rollback after it has restored the second file.
                fs::create_dir(&obstruction)?;
                return Err(std::io::Error::other("injected sync failure"));
            }
            sync_parent_dir(target)
        });
        assert!(result.unwrap_err().to_string().contains("rollback"));
        assert!(journal.is_file());
        assert_eq!(fs::read(&first).unwrap(), b"new");
        assert_eq!(fs::read(&second).unwrap(), b"old");
        let another = StagedPrivateFile::stage(&second, b"third").unwrap();
        assert!(commit_staged_files_with_journal(&dir, vec![another]).is_err());
        fs::remove_dir(obstruction).unwrap();
        recover_pending_rekey_journal(&dir).unwrap();
        assert!(!journal.exists());
        for target in [&first, &second] {
            assert_eq!(fs::read(target).unwrap(), b"new");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_sync_propagates_real_io_errors() {
        let dir = temp_data_dir("fluxd-wallet-missing-parent");
        let err = sync_parent_dir(&dir.join("wallet.dat")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn m11_rekey_journal_recovers_forward_and_rejects_path_traversal() {
        let data_dir = temp_data_dir("fluxd-wallet-m11-journal");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        let addr = wallet.generate_new_address(true).expect("addr");
        let secrets = wallet.encode_secrets_blob(false).expect("encode secrets");
        let wallet_bytes = wallet
            .encode_wallet_file_bytes(None, None, &secrets, None)
            .expect("encode");
        drop(wallet);

        // Simulate crash after writing journal + staged files before final renames.
        let staged_wallet = data_dir.join("wallet.dat.stage.test");
        let staged_sidecar = data_dir.join("sidecar.json.stage.test");
        write_private_file_atomic(&staged_wallet, &wallet_bytes).expect("write staged wallet");
        write_private_file_atomic(&staged_sidecar, br#"{"recovered":true}"#)
            .expect("write staged sidecar");
        let journal = RekeyJournal {
            version: 1,
            entries: vec![
                RekeyJournalEntry {
                    staged_name: "sidecar.json.stage.test".to_string(),
                    target_name: "sidecar.json".to_string(),
                },
                RekeyJournalEntry {
                    staged_name: "wallet.dat.stage.test".to_string(),
                    target_name: "wallet.dat".to_string(),
                },
            ],
        };
        let journal_path = data_dir.join(WALLET_REKEY_JOURNAL_FILE_NAME);
        write_private_file_atomic(&journal_path, &serde_json::to_vec(&journal).unwrap())
            .expect("write journal");

        let recovered =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("replay journal on load");
        assert!(!journal_path.exists());
        assert!(!staged_sidecar.exists());
        assert_eq!(
            fs::read_to_string(data_dir.join("sidecar.json")).unwrap(),
            r#"{"recovered":true}"#
        );
        assert!(recovered.dump_wif_for_address(&addr).unwrap().is_some());
        drop(recovered);

        // Malicious journal with path traversal must be rejected.
        let bad_journal = RekeyJournal {
            version: 1,
            entries: vec![RekeyJournalEntry {
                staged_name: "../escape".to_string(),
                target_name: "wallet.dat".to_string(),
            }],
        };
        write_private_file_atomic(&journal_path, &serde_json::to_vec(&bad_journal).unwrap())
            .expect("write bad journal");
        assert!(Wallet::load_or_create(&data_dir, Network::Regtest).is_err());

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn c_l10_and_c_l20_kdf_parameter_bounds_and_staged_unlock_atomicity() {
        // C-L20: excessive or zero KDF parameters must fail validation and decode.
        let too_much_mem = WalletKdfParams {
            salt: [7u8; WALLET_ENCRYPTION_SALT_BYTES],
            mem_kib: MAX_WALLET_KDF_MEM_KIB + 1,
            iters: 3,
            parallelism: 1,
        };
        assert!(validate_wallet_kdf_params(&too_much_mem).is_err());
        assert!(derive_wallet_key("pass", &too_much_mem).is_err());

        let too_many_iters = WalletKdfParams {
            salt: [7u8; WALLET_ENCRYPTION_SALT_BYTES],
            mem_kib: 64 * 1024,
            iters: MAX_WALLET_KDF_ITERS + 1,
            parallelism: 1,
        };
        assert!(validate_wallet_kdf_params(&too_many_iters).is_err());

        let too_much_par = WalletKdfParams {
            salt: [7u8; WALLET_ENCRYPTION_SALT_BYTES],
            mem_kib: 64 * 1024,
            iters: 3,
            parallelism: MAX_WALLET_KDF_PARALLELISM + 1,
        };
        assert!(validate_wallet_kdf_params(&too_much_par).is_err());

        let zero_mem = WalletKdfParams {
            salt: [7u8; WALLET_ENCRYPTION_SALT_BYTES],
            mem_kib: 0,
            iters: 3,
            parallelism: 1,
        };
        assert!(validate_wallet_kdf_params(&zero_mem).is_err());

        // Verify Wallet::decode rejects a serialized wallet with out-of-bounds KDF params.
        let data_dir = temp_data_dir("fluxd-wallet-c-l20-decode");
        fs::create_dir_all(&data_dir).expect("create data dir");
        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        wallet.encryptwallet("kdf-bound-pass").expect("encrypt");
        let mut bad_enc = wallet.encrypted_secrets.clone().expect("encrypted");
        bad_enc.kdf.mem_kib = MAX_WALLET_KDF_MEM_KIB + 1024;
        let bad_ct = bad_enc.ciphertext.clone();
        let encoded_bad = wallet
            .encode_wallet_file_bytes(Some(&bad_enc), None, &bad_ct, None)
            .expect("encode bad");
        assert!(Wallet::decode(&wallet.path, Network::Regtest, &encoded_bad).is_err());

        // C-L10: failed apply_secrets_blob must leave live wallet state completely unchanged.
        assert!(wallet.apply_secrets_blob(&[0xffu8; 4]).is_err());
        assert!(wallet.keys.iter().all(|k| k.secret.is_none()));
        assert!(wallet.keypool.iter().all(|e| e.key.secret.is_none()));
        assert!(wallet.sapling_keys.iter().all(|s| s.extsk.is_none()));

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn unlock_drops_orphaned_keypool_entries_so_getnewaddress_never_returns_unspendable_key_m3() {
        let data_dir = temp_data_dir("fluxd-wallet-m3-orphan-keypool");
        fs::create_dir_all(&data_dir).expect("create data dir");
        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        wallet.refill_keypool(4).expect("refill keypool");
        wallet.encryptwallet("orphan-pool-pass").expect("encrypt");
        assert!(wallet.keypool.len() >= 2);

        // Inject a synthetic orphaned public-only keypool entry at the front of the keypool
        // (simulating a damaged wallet whose encrypted blob lacks the secret for that keypool entry).
        let mut orphan_key = wallet
            .generate_unique_key(true)
            .expect("generate orphan template");
        let orphan_addr = orphan_key.address(Network::Regtest).expect("orphan addr");
        let orphan_hash = orphan_key.key_hash;
        orphan_key.secret = None;
        wallet.keypool.push_front(KeyPoolEntry {
            key: orphan_key,
            created_at: 1,
        });

        // M1: Unauthenticated injection of a forged public-only keypool entry is caught
        // immediately by the v17 security index MAC before unlock proceeds.
        assert!(
            wallet.walletpassphrase("orphan-pool-pass", 60).is_err(),
            "M1 header MAC must reject tampered keypool injection"
        );
        assert!(wallet.integrity_alert().is_some());

        // Legacy/damaged-wallet recovery mode (valid MAC over a pre-damaged wallet whose
        // encrypted blob lacks the secret for a keypool entry): unlock must drop the orphaned
        // keypool entry so neither getnewaddress nor change can hand out an unspendable address.
        let enc = wallet.encrypted_secrets.clone().expect("enc");
        let dek = unwrap_wallet_dek(
            Network::Regtest,
            &derive_wallet_key("orphan-pool-pass", &enc.kdf).expect("kdf"),
            enc.wrapped_dek.as_ref().expect("wrapped"),
        )
        .expect("unwrap dek");
        wallet.header_mac =
            Some(wallet.compute_security_index_mac(&dek, &enc.nonce, &enc.ciphertext));
        wallet
            .walletpassphrase("orphan-pool-pass", 60)
            .expect("unlock damaged wallet");
        assert!(
            !wallet
                .keypool
                .iter()
                .any(|entry| entry.key.key_hash == orphan_hash),
            "orphaned keypool entry must be removed during unlock"
        );
        let issued = wallet
            .generate_new_address(true)
            .expect("getnewaddress must succeed using intact keys");
        assert_ne!(
            issued, orphan_addr,
            "getnewaddress must never return an orphaned keypool address"
        );
        assert!(
            wallet
                .keys
                .iter()
                .find(|k| k.address(Network::Regtest).ok().as_deref() == Some(issued.as_str()))
                .and_then(|k| k.secret)
                .is_some(),
            "issued address must have a live private key"
        );

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn wallet_encrypt_and_passphrase_change_reject_weak_passphrases() {
        let data_dir = temp_data_dir("fluxd-wallet-weak-pass-test");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        for weak in [
            "",
            "   ",
            "        ",
            "a       ",
            "short",
            "1234567",
            "aaaaaaaa",
            "a a a a a a a a",
            "000000000000",
            "password",
            "PASSWORD",
            "12345678",
            "87654321",
            "abcdefgh",
            "qwerty123",
        ] {
            assert!(
                wallet.encryptwallet(weak).is_err(),
                "encryptwallet must reject weak passphrase {weak:?}"
            );
            assert!(!wallet.is_encrypted());
        }

        wallet
            .encryptwallet("correct-horse-battery-staple")
            .expect("strong passphrase succeeds");
        for weak in ["", "        ", "1234567", "bbbbbbbb"] {
            assert!(
                wallet
                    .walletpassphrasechange("correct-horse-battery-staple", weak)
                    .is_err(),
                "walletpassphrasechange must reject weak new passphrase {weak:?}"
            );
        }
        wallet
            .walletpassphrasechange(
                "correct-horse-battery-staple",
                "second-strong-passphrase-2026",
            )
            .expect("strong passphrase rotation succeeds");
        wallet
            .walletpassphrase("second-strong-passphrase-2026", 60)
            .expect("unlock with rotated strong passphrase");

        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn hd_wallet_derivation_recovery_m1_m2_l6_l8_l9_invariants() {
        let data_dir = temp_data_dir("fluxd-wallet-hd-full-suite");
        fs::create_dir_all(&data_dir).expect("create data dir");

        // 1. Brand-new wallet initializes with a 24-word BIP-39 HD seed.
        let mut wallet = Wallet::load_or_create(&data_dir, Network::Regtest).expect("wallet");
        assert!(wallet.has_hd_seed());
        let pre_enc_fp = wallet.hd_meta().expect("hd meta").fingerprint;
        // Encrypt-before-reveal guard blocks unencrypted mnemonic export by default.
        assert!(wallet.export_hd_mnemonic(false).is_err());
        let (pre_enc_mnemonic, _) = wallet
            .export_hd_mnemonic(true)
            .expect("explicit unencrypted export");
        assert_eq!(pre_enc_mnemonic.split_whitespace().count(), 24);

        let pre_enc_addr = wallet.generate_new_address(true).expect("pre-enc addr");
        let pre_enc_change = wallet
            .generate_new_change_address(true)
            .expect("pre-enc change");
        let pre_enc_z = wallet
            .generate_new_sapling_address_bytes()
            .expect("pre-enc z");
        assert_ne!(pre_enc_addr, pre_enc_change);
        assert!(wallet.keypool_size() >= DEFAULT_KEYPOOL_SIZE);

        // 2. M2: encryptwallet rotates the pre-encryption HD seed, keypool, and Sapling key,
        //    while keeping pre-encryption addresses spendable/dumpable.
        wallet
            .encryptwallet("correct-horse-battery-staple")
            .expect("encryptwallet");
        let post_enc_meta = wallet.hd_meta().expect("post-enc hd meta").clone();
        assert_ne!(
            post_enc_meta.fingerprint, pre_enc_fp,
            "M2: encryptwallet must rotate pre-encryption HD seed"
        );
        assert!(!post_enc_meta.seed_backed_up);

        // L9: On disk, encrypted wallet.dat omits raw pubkeys for unissued look-ahead keypool
        //     entries and stores no plaintext xpub strings.
        let raw_on_disk = fs::read(&wallet.path).expect("read wallet.dat");
        assert!(
            !raw_on_disk.windows(4).any(|w| w == b"xpub" || w == b"xprv"),
            "L9: encrypted wallet.dat must not contain plaintext xpub/xprv"
        );
        let reloaded_locked =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload locked");
        assert!(
            reloaded_locked
                .keypool
                .iter()
                .all(|entry| entry.key.pubkey_bytes.is_empty()),
            "L9: unissued look-ahead keypool entries must omit raw pubkeys on disk"
        );

        // 3. M1: Tampering with the public security index OR stripping the MAC fails unlock.
        let mut tampered_mac =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload tampered");
        tampered_mac.header_mac = Some([0xAAu8; 32]);
        assert!(tampered_mac
            .walletpassphrase("correct-horse-battery-staple", 60)
            .is_err());
        assert!(tampered_mac.integrity_alert().is_some());
        assert!(
            tampered_mac.generate_new_address(true).is_err(),
            "wallet must refuse issuing addresses while integrity alert is active"
        );
        let mut stripped_mac =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload stripped");
        stripped_mac.header_mac = None;
        assert!(
            stripped_mac
                .walletpassphrase("correct-horse-battery-staple", 60)
                .is_err(),
            "M1: stripping header_mac must fail unlock via AEAD require_header_mac flag"
        );

        // 4. Normal unlock recovers pre-encryption addresses AND derives new post-encryption HD keys.
        let mut unlocked = reloaded_locked;
        unlocked
            .walletpassphrase("correct-horse-battery-staple", 120)
            .expect("unlock");
        assert!(unlocked.sidecars_sealed());
        assert!(unlocked
            .dump_wif_for_address(&pre_enc_addr)
            .expect("dump pre-enc")
            .is_some());
        assert!(unlocked
            .sapling_extsk_for_address(&pre_enc_z)
            .expect("pre-enc sapling still spendable")
            .is_some());
        let (post_enc_mnemonic, _) = unlocked
            .export_hd_mnemonic(false)
            .expect("export post-enc mnemonic");
        assert_ne!(post_enc_mnemonic.as_str(), pre_enc_mnemonic.as_str());
        unlocked.confirm_hd_seed_backup().expect("confirm backup");
        assert!(unlocked.hd_meta().unwrap().seed_backed_up);

        let post_addr_0 = unlocked.generate_new_address(true).expect("post addr 0");
        let post_addr_1 = unlocked.generate_new_address(true).expect("post addr 1");
        let post_chg_0 = unlocked
            .generate_new_change_address(true)
            .expect("post chg 0");
        let post_z_0 = unlocked
            .generate_new_sapling_address_bytes()
            .expect("post z 0");

        // 5. L8: Full DEK rotation re-encrypts wallet.dat with a fresh DEK so an older backup
        //    ciphertext cannot be swapped in or decrypted with the new DEK.
        let backup_before_rekey = fs::read(&unlocked.path).expect("read before rekey");
        unlocked
            .walletpassphrasechange_with_rekey(
                "correct-horse-battery-staple",
                "second-strong-passphrase-99",
                true,
            )
            .expect("full DEK rekey");
        let bytes_after_rekey = fs::read(&unlocked.path).expect("read after rekey");
        assert_ne!(backup_before_rekey, bytes_after_rekey);
        unlocked.walletlock().expect("lock");
        assert!(unlocked
            .walletpassphrase("correct-horse-battery-staple", 60)
            .is_err());
        unlocked
            .walletpassphrase("second-strong-passphrase-99", 60)
            .expect("unlock with new pass");

        // 6. L6: Truncated public index entries are reconstructed from the decrypted secrets blob.
        let saved_count = unlocked.keys.len();
        let dek = *unlocked.unlocked_key.as_ref().expect("unlocked dek");
        let mut truncated =
            Wallet::load_or_create(&data_dir, Network::Regtest).expect("reload for L6");
        truncated.keys.truncate(1);
        truncated.sapling_keys.clear();
        let enc = truncated.encrypted_secrets.clone().expect("enc");
        let new_mac = truncated.compute_security_index_mac(&dek, &enc.nonce, &enc.ciphertext);
        truncated.header_mac = Some(new_mac);
        truncated
            .walletpassphrase("second-strong-passphrase-99", 60)
            .expect("L6 unlock reconstructs missing keys");
        assert!(
            truncated.keys.len() >= saved_count,
            "L6: truncated transparent keys must be recovered from secrets blob"
        );
        assert!(
            !truncated.sapling_keys.is_empty(),
            "L6: truncated Sapling keys must be recovered from secrets blob"
        );

        // 7. Full recovery from the 24-word mnemonic reproduces every post-encryption receive,
        //    change, and Sapling address deterministically on a brand-new data_dir.
        let restore_dir = temp_data_dir("fluxd-wallet-hd-restore");
        fs::create_dir_all(&restore_dir).expect("create restore dir");
        let mut restored =
            Wallet::load_or_create(&restore_dir, Network::Regtest).expect("fresh wallet");
        let summary = restored
            .restore_from_hd_mnemonic(post_enc_mnemonic.as_str(), "", 0, 20, true)
            .expect("restore from mnemonic");
        assert_eq!(summary.fingerprint, post_enc_meta.fingerprint_hex());
        assert!(restored
            .dump_wif_for_address(&post_addr_0)
            .expect("dump post 0")
            .is_some());
        assert!(restored
            .dump_wif_for_address(&post_addr_1)
            .expect("dump post 1")
            .is_some());
        assert!(restored
            .dump_wif_for_address(&post_chg_0)
            .expect("dump post chg 0")
            .is_some());
        assert!(restored
            .sapling_extsk_for_address(&post_z_0)
            .expect("sapling recovered")
            .is_some());

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&restore_dir);
    }

    fn write_legacy_v16_encrypted_wallet_fixture(dir: &Path, pass: &str) -> (String, [u8; 32]) {
        let mut w = Wallet::load_or_create(dir, Network::Regtest).expect("wallet");
        w.hd_meta = None;
        w.hd_seed = None;
        let addr = w.generate_new_address(true).expect("legacy addr");

        let mut blob = Encoder::new();
        blob.write_u32_le(WALLET_SECRETS_VERSION_V1);
        let mut secrets: Vec<([u8; 32], bool)> = Vec::new();
        for k in &w.keys {
            secrets.push((k.secret.expect("secret"), k.compressed));
        }
        for e in &w.keypool {
            secrets.push((e.key.secret.expect("secret"), e.key.compressed));
        }
        blob.write_varint(secrets.len() as u64);
        for (s, c) in &secrets {
            blob.write_bytes(s);
            blob.write_u8(u8::from(*c));
        }
        blob.write_varint(0); // sapling count
        let blob_bytes = blob.into_inner();

        let (kdf, kek) = new_wallet_kdf(pass).expect("kdf");
        let dek = crate::crypto_rng::random_array::<32>().expect("dek");
        let wrapped = wrap_wallet_dek(Network::Regtest, &kek, &dek).expect("wrap");
        let mut nonce = [0u8; WALLET_ENCRYPTION_NONCE_BYTES];
        crate::crypto_rng::fill_os_random(&mut nonce).expect("nonce");
        let ct = encrypt_wallet_secrets(Network::Regtest, &dek, &nonce, &blob_bytes)
            .expect("encrypt v1 blob");
        let enc = WalletEncryptedSecrets {
            kdf,
            wrapped_dek: Some(wrapped),
            nonce,
            ciphertext: ct.clone(),
        };
        w.header_mac = None;
        let v16 = w
            .encode_wallet_file_bytes(Some(&enc), Some(nonce), &ct, None)
            .expect("encode v16");
        assert_eq!(u32::from_le_bytes(v16[0..4].try_into().unwrap()), 16);
        let path = w.path.clone();
        drop(w);
        fs::write(&path, &*v16).expect("write v16");
        (addr, *dek)
    }

    #[test]
    fn legacy_v16_encrypted_wallet_locked_saves_and_first_unlock_upgrade() {
        let dir = temp_data_dir("fluxd-wallet-v16-upgrade");
        fs::create_dir_all(&dir).unwrap();
        let (addr, dek) = write_legacy_v16_encrypted_wallet_fixture(&dir, "legacy-pass-0.1.3");

        // Plant a legacy 0.1.3-style sealed pq_vault.json (encrypted secrets, no MAC).
        let mut pq = crate::pq_vault::PqVaultStore::generate_new().unwrap();
        let _ = pq
            .allocate_deterministic_single(Network::Regtest, 1)
            .unwrap();
        pq.seal_secrets_with_key(Network::Regtest, &dek).unwrap();
        pq.integrity_mac_hex = None;
        pq.save(&dir).unwrap();

        // 1. Load v16 encrypted wallet and perform routine locked saves + backup.
        let mut w = Wallet::load_or_create(&dir, Network::Regtest).expect("load v16");
        assert!(w.is_encrypted());
        assert!(w.header_mac.is_none());
        w.record_txids([[0x11u8; 32]]).expect("locked record_txids");
        w.set_pay_tx_fee_per_kb(1234).expect("locked set fee");
        let bak = dir.join("locked-backup.dat");
        w.backup_to(&bak).expect("locked backup_to");
        let on_disk = fs::read(dir.join(WALLET_FILE_NAME)).unwrap();
        assert_eq!(
            u32::from_le_bytes(on_disk[0..4].try_into().unwrap()),
            16,
            "locked saves on legacy pre-v17 encrypted wallet must stay v16"
        );
        drop(w);

        // 2. Reload BOTH wallet.dat and the backup cleanly before unlock.
        let bdir = temp_data_dir("fluxd-wallet-v16-upgrade-bak");
        fs::create_dir_all(&bdir).unwrap();
        fs::copy(&bak, bdir.join(WALLET_FILE_NAME)).unwrap();
        assert!(Wallet::load_or_create(&bdir, Network::Regtest).is_ok());

        // 3. First unlock upgrades wallet.dat to v17 + header_mac + sidecars_sealed and MACs pq_vault.json.
        let mut w = Wallet::load_or_create(&dir, Network::Regtest).expect("reload v16");
        w.walletpassphrase("legacy-pass-0.1.3", 600)
            .expect("first unlock");
        assert!(w.header_mac.is_some());
        assert!(w.sidecars_sealed());
        assert!(w.dump_wif_for_address(&addr).unwrap().is_some());
        let upgraded_disk = fs::read(dir.join(WALLET_FILE_NAME)).unwrap();
        assert_eq!(
            u32::from_le_bytes(upgraded_disk[0..4].try_into().unwrap()),
            WALLET_FILE_VERSION
        );
        let pq_after = crate::pq_vault::PqVaultStore::load(&dir).unwrap().unwrap();
        assert!(pq_after.integrity_mac_hex.is_some());
        drop(w);

        // 4. Subsequent plaintext sidecar downgrade is now caught and raises integrity_alert on unlock.
        let evil = crate::pq_vault::PqVaultStore::generate_new().unwrap();
        evil.save(&dir).unwrap();
        let mut w2 = Wallet::load_or_create(&dir, Network::Regtest).expect("reload v17");
        w2.walletpassphrase("legacy-pass-0.1.3", 600)
            .expect("unlock surfaces sidecar alert");
        assert!(w2.integrity_alert().is_some());
        assert!(w2.generate_new_address(true).is_err());
        assert!(crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir, &w2).is_err());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&bdir);
    }

    #[test]
    fn passphrase_change_blocks_v16_downgrade_sidecar_downgrade_and_skips_corrupt_bak() {
        let dir = temp_data_dir("fluxd-wallet-m1-rekey-guards");
        fs::create_dir_all(&dir).unwrap();
        let mut w = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        let _ = w.generate_new_address(true).unwrap();
        let _ = w.generate_new_sapling_address_bytes().unwrap();
        w.encryptwallet("victim-passphrase-1").unwrap();
        w.walletpassphrase("victim-passphrase-1", 600).unwrap();
        let mut pq = crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir, &w).unwrap();
        let _ = pq
            .allocate_deterministic_single(Network::Regtest, 1)
            .unwrap();
        pq.save_with_wallet(&dir, &w).unwrap();
        w.walletlock().unwrap();
        let orig_wallet_bytes = fs::read(&w.path).unwrap();
        let orig_pq_bytes = fs::read(crate::pq_vault::PqVaultStore::path_for(&dir)).unwrap();
        drop(w);

        // 1. Downgrade v17 -> v16 (strip MAC + tamper sapling viewing key):
        //    BOTH fast passphrase change AND full DEK rotation MUST refuse.
        let mut t = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        let attacker_extsk = ExtendedSpendingKey::master(&[0x66u8; 32]).to_bytes();
        t.sapling_keys[0].extfvk = sapling_extfvk_from_extsk(&attacker_extsk).unwrap();
        let ct = t.encrypted_secrets.as_ref().unwrap().ciphertext.clone();
        t.header_mac = None;
        let v16 = t.encode_wallet_file_bytes(None, None, &ct, None).unwrap();
        assert_eq!(u32::from_le_bytes(v16[0..4].try_into().unwrap()), 16);
        let path = t.path.clone();
        drop(t);
        fs::write(&path, &*v16).unwrap();

        let mut victim = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(victim
            .walletpassphrasechange("victim-passphrase-1", "victim-passphrase-2")
            .is_err());
        assert!(victim.integrity_alert().is_some());
        let mut victim_fresh = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(victim_fresh
            .walletpassphrasechange_with_rekey("victim-passphrase-1", "victim-passphrase-2", true)
            .is_err());
        assert!(victim_fresh.integrity_alert().is_some());

        // Restore genuine v17 wallet.dat.
        fs::write(&path, &orig_wallet_bytes).unwrap();

        // 2. Plant plaintext pq_vault.json on sealed v17 wallet: full DEK rotation MUST refuse
        //    instead of sealing/laundering the attacker sidecar.
        let evil_pq = crate::pq_vault::PqVaultStore::generate_new().unwrap();
        evil_pq.save(&dir).unwrap();
        let mut v2 = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(v2
            .walletpassphrasechange_with_rekey("victim-passphrase-1", "victim-passphrase-2", true)
            .is_err());
        assert!(v2.integrity_alert().is_some());

        // Restore genuine sealed pq_vault.json and add a corrupt .bak.* file:
        // full DEK rotation MUST skip the corrupt backup and succeed on live files.
        fs::write(
            crate::pq_vault::PqVaultStore::path_for(&dir),
            &orig_pq_bytes,
        )
        .unwrap();
        fs::write(dir.join("pq_vault.json.bak.1700000999"), b"{not valid json").unwrap();
        let mut v3 = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        v3.walletpassphrasechange_with_rekey("victim-passphrase-1", "victim-passphrase-2", true)
            .expect("live DEK rotation succeeds despite corrupt .bak.*");
        v3.walletpassphrase("victim-passphrase-2", 600)
            .expect("unlock after rekey");
        assert!(crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir, &v3).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hd_index_tampering_caught_by_mac_and_hardened_index_rejected() {
        let dir = temp_data_dir("fluxd-wallet-m3-hd-index");
        fs::create_dir_all(&dir).unwrap();
        let mut w = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        w.encryptwallet("strong-m3-passphrase-1").unwrap();
        // Locked confirm_hd_seed_backup must fail so seed_backed_up remains MAC-authenticated.
        assert!(matches!(
            w.confirm_hd_seed_backup(),
            Err(WalletError::WalletLocked)
        ));
        let path = w.path.clone();
        drop(w);

        // Tamper hd_meta.next_receive_index without modifying ciphertext -> MAC must reject.
        let mut t = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        t.hd_meta.as_mut().unwrap().next_receive_index = 5_000_000;
        let ct = t.encrypted_secrets.as_ref().unwrap().ciphertext.clone();
        let bytes = t.encode_wallet_file_bytes(None, None, &ct, None).unwrap();
        drop(t);
        fs::write(&path, &*bytes).unwrap();

        let mut v = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(v.walletpassphrase("strong-m3-passphrase-1", 600).is_err());
        assert!(v.integrity_alert().is_some());

        // Setting next_receive_index into the hardened bit range must fail decode immediately.
        let mut t2 = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        t2.hd_meta.as_mut().unwrap().next_receive_index = 0x8000_0000;
        let ct2 = t2.encrypted_secrets.as_ref().unwrap().ciphertext.clone();
        let bytes2 = t2.encode_wallet_file_bytes(None, None, &ct2, None).unwrap();
        drop(t2);
        assert!(Wallet::decode(&path, Network::Regtest, &bytes2).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_guards_sapling_creates_backup_and_hd_sapling_derives_with_imported_key() {
        let dir = temp_data_dir("fluxd-wallet-m4-sapling-guard");
        fs::create_dir_all(&dir).unwrap();
        let mut w = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        // Import an external Sapling key BEFORE generating a z-address: HD Sapling account 0
        // must still be derived and used as the primary z-address key.
        let external_extsk = ExtendedSpendingKey::master(&[0x55u8; 32]).to_bytes();
        w.import_sapling_extsk(external_extsk).unwrap();
        let hd_z = w.generate_new_sapling_address_bytes().unwrap();
        let expected_hd_extsk = w.hd_seed.as_ref().unwrap().derive_sapling_extsk(0).unwrap();
        assert_eq!(
            w.sapling_extsk_for_address(&hd_z).unwrap(),
            Some(*expected_hd_extsk),
            "HD wallet must derive ZIP-32 Sapling account 0 even when an imported Sapling key exists"
        );

        // Non-forced restore must refuse a wallet that only has Sapling keys.
        const ABANDON_ART: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
        assert!(w
            .restore_from_hd_mnemonic(ABANDON_ART, "", 0, 20, false)
            .is_err());

        // Forced restore writes an atomic 0600 pre-restore backup before replacing.
        let summary = w
            .restore_from_hd_mnemonic(ABANDON_ART, "", 0, 20, true)
            .expect("forced restore");
        let bak_path = PathBuf::from(summary.backup_path.expect("pre-restore backup path"));
        assert!(bak_path.exists());
        let restored_from_bak_dir = temp_data_dir("fluxd-wallet-m4-pre-restore-verify");
        fs::create_dir_all(&restored_from_bak_dir).unwrap();
        fs::copy(&bak_path, restored_from_bak_dir.join(WALLET_FILE_NAME)).unwrap();
        let old_wallet =
            Wallet::load_or_create(&restored_from_bak_dir, Network::Regtest).expect("load backup");
        assert!(old_wallet.sapling_address_is_mine(&hd_z).unwrap());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&restored_from_bak_dir);
    }

    #[test]
    fn preserve_seed_encrypt_inserts_hd_sapling_key_and_keypool_reuse_tampering_rejected() {
        // N3: Import an external Sapling key, confirm HD backup, encrypt (preserve-seed path),
        // then call generate_new_sapling_address_bytes while LOCKED -> must derive from HD account 0.
        let dir = temp_data_dir("fluxd-wallet-n3-n4-n5-n6");
        fs::create_dir_all(&dir).unwrap();
        let mut w = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        let expected_hd_extsk = w.hd_seed.as_ref().unwrap().derive_sapling_extsk(0).unwrap();
        let external_extsk = ExtendedSpendingKey::master(&[0x77u8; 32]).to_bytes();
        w.import_sapling_extsk(external_extsk).unwrap();
        w.confirm_hd_seed_backup().unwrap();
        w.encryptwallet("strong-n3-passphrase-1").unwrap();
        // Wallet is now LOCKED after encryptwallet.
        let locked_z = w.generate_new_sapling_address_bytes().unwrap();
        w.walletpassphrase("strong-n3-passphrase-1", 600).unwrap();
        assert_eq!(
            w.sapling_extsk_for_address(&locked_z).unwrap(),
            Some(*expected_hd_extsk),
            "locked z_getnewaddress after preserve-seed encryptwallet must derive from HD Sapling account 0"
        );

        // N4: Moving an already-issued key back into `keypool` keeps keys ∪ keypool MAC identical
        // but must be caught and rejected on unlock and passphrase change via AEAD issued-key set.
        let _issued = w.generate_new_address(true).unwrap();
        w.refill_keypool(5).unwrap();
        w.walletlock().unwrap();
        let path = w.path.clone();
        drop(w);

        let mut tampered = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        let issued_key = tampered.keys.pop().expect("issued key");
        tampered.keypool.push_front(KeyPoolEntry {
            key: issued_key,
            created_at: 1,
        });
        let ct = tampered
            .encrypted_secrets
            .as_ref()
            .unwrap()
            .ciphertext
            .clone();
        let bytes = tampered
            .encode_wallet_file_bytes(None, None, &ct, None)
            .unwrap();
        drop(tampered);
        fs::write(&path, &*bytes).unwrap();

        let mut victim = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(
            victim
                .walletpassphrase("strong-n3-passphrase-1", 600)
                .is_err(),
            "N4: moving an issued key back into keypool must fail unlock"
        );
        assert!(victim.integrity_alert().is_some());

        let mut victim2 = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(
            victim2
                .walletpassphrasechange("strong-n3-passphrase-1", "strong-n3-passphrase-2")
                .is_err(),
            "N4: moving an issued key back into keypool must fail passphrase change"
        );
        assert!(victim2.integrity_alert().is_some());

        // N5: Unencrypted pre-restore backup detection works cleanly.
        let dir2 = temp_data_dir("fluxd-wallet-n5-backups");
        fs::create_dir_all(&dir2).unwrap();
        let mut w2 = Wallet::load_or_create(&dir2, Network::Regtest).unwrap();
        let _ = w2.generate_new_address(true).unwrap();
        const ABANDON_ART: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
        let _ = w2
            .restore_from_hd_mnemonic(ABANDON_ART, "", 0, 20, true)
            .unwrap();
        assert_eq!(w2.find_unencrypted_pre_restore_backups().len(), 1);
        w2.encryptwallet("strong-n5-passphrase-1").unwrap();
        assert_eq!(w2.find_unencrypted_pre_restore_backups().len(), 1);

        // N6: Flux-only SSP pairing is treated as populated and never reset on encryptwallet.
        let dir3 = temp_data_dir("fluxd-wallet-n6-ssp-flux");
        fs::create_dir_all(&dir3).unwrap();
        let mut w3 = Wallet::load_or_create(&dir3, Network::Regtest).unwrap();
        let mut ssp =
            crate::ssp::SspVaultState::load_or_create_with_wallet(&dir3, None, &w3).unwrap();
        let orig_ssp_seed = ssp.master_seed_hex.clone();
        ssp.key_flux_xpub = Some(ssp.wallet_flux_xpub.clone());
        ssp.save_with_wallet(&dir3, &w3).unwrap();
        assert!(crate::ssp::has_populated_state(&dir3));
        w3.encryptwallet("strong-n6-passphrase-1").unwrap();
        w3.walletpassphrase("strong-n6-passphrase-1", 600).unwrap();
        let post_ssp = crate::ssp::SspVaultState::load_unsealed_with_wallet(&dir3, &w3)
            .unwrap()
            .unwrap();
        assert_eq!(
            post_ssp.master_seed_hex, orig_ssp_seed,
            "N6: Flux-only paired SSP state must not be overwritten on encryptwallet"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
        let _ = fs::remove_dir_all(&dir3);
    }

    #[test]
    fn round2_audit_secrets_cap_sapling_order_and_sidecar_pre_restore_backups() {
        // Finding 2: `encode_secrets_blob` never reallocates with many issued keys + HD + Sapling.
        let dir = temp_data_dir("fluxd-wallet-r2-cap-sapling");
        fs::create_dir_all(&dir).unwrap();
        let mut w = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        for _ in 0..50 {
            let _ = w.generate_new_address(true).unwrap();
        }
        let expected_cap = 64
            + (w.keys.len() + w.keypool.len()) * 33
            + w.sapling_keys.len() * 169
            + w.hd_seed.as_ref().map_or(0, |s| 80 + s.entropy.len())
            + w.retired_hd_seeds
                .iter()
                .map(|s| 80 + s.entropy.len())
                .sum::<usize>()
            + w.keys.len() * 20
            + 9;
        let blob = w.encode_secrets_blob(true).expect("encode_secrets_blob");
        assert_eq!(
            blob.capacity(),
            expected_cap,
            "encode_secrets_blob must keep its exact preallocated capacity without reallocating"
        );

        // Finding 3: On an encrypted HD wallet with zero prior Sapling keys, `import_sapling_extsk`
        // materializes HD Sapling account 0 at index 0 so locked `z_getnewaddress` still derives
        // from the HD seed rather than the imported key.
        w.encryptwallet("strong-r2-passphrase-1").unwrap();
        w.walletpassphrase("strong-r2-passphrase-1", 600).unwrap();
        let hd_extsk = w.hd_seed.as_ref().unwrap().derive_sapling_extsk(0).unwrap();
        let imported_extsk = ExtendedSpendingKey::master(&[0x55u8; 32]).to_bytes();
        assert!(w.import_sapling_extsk(imported_extsk).unwrap());
        w.walletlock().unwrap();
        let locked_z = w.generate_new_sapling_address_bytes().unwrap();
        w.walletpassphrase("strong-r2-passphrase-1", 600).unwrap();
        assert_eq!(
            w.sapling_extsk_for_address(&locked_z).unwrap(),
            Some(*hd_extsk),
            "locked z_getnewaddress after z_importkey on encrypted HD wallet must derive from HD account 0"
        );

        // Finding 5: Swapping `sapling_keys[0]` and `sapling_keys[1]` in wallet.dat must fail
        // header MAC verification on unlock and raise an integrity alert.
        w.walletlock().unwrap();
        let wallet_path = w.path.clone();
        drop(w);
        let mut tampered = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(tampered.sapling_keys.len() >= 2);
        tampered.sapling_keys.swap(0, 1);
        let ct = tampered
            .encrypted_secrets
            .as_ref()
            .unwrap()
            .ciphertext
            .clone();
        let tampered_bytes = tampered
            .encode_wallet_file_bytes(None, None, &ct, None)
            .unwrap();
        drop(tampered);
        fs::write(&wallet_path, &*tampered_bytes).unwrap();
        let mut victim = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        assert!(
            victim
                .walletpassphrase("strong-r2-passphrase-1", 600)
                .is_err(),
            "swapping sapling_keys order must fail header MAC verification on unlock"
        );
        assert!(victim.integrity_alert().is_some());

        // Finding 4: `find_unencrypted_pre_restore_backups` detects BOTH wallet-pre-restore-*.dat
        // (via 14-byte header read) AND plaintext sidecar backups (pq_vault, pq_timelock, ssp),
        // and continues warning even after wallet-pre-restore-*.dat is removed.
        let dir2 = temp_data_dir("fluxd-wallet-r2-n5-sidecars");
        fs::create_dir_all(&dir2).unwrap();
        let mut w2 = Wallet::load_or_create(&dir2, Network::Regtest).unwrap();
        let _ = w2.generate_new_address(true).unwrap();
        let mut pq = crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir2, &w2).unwrap();
        let _ = pq
            .allocate_deterministic_single(Network::Regtest, 1)
            .unwrap();
        pq.save_with_wallet(&dir2, &w2).unwrap();
        let mut ssp =
            crate::ssp::SspVaultState::load_or_create_with_wallet(&dir2, None, &w2).unwrap();
        ssp.key_flux_xpub = Some(ssp.wallet_flux_xpub.clone());
        ssp.save_with_wallet(&dir2, &w2).unwrap();
        let mut tl = crate::pq_timelock::PqTimelockVaultStore::new();
        let (owner_sk, owner_pk) = crate::pq_timelock::generate_fresh_keypair().unwrap();
        let (_heir_sk, heir_pk) = crate::pq_timelock::generate_fresh_keypair().unwrap();
        let owner_pre = *crate::pq_timelock::generate_fresh_preimage().unwrap();
        let heir_pre = *crate::pq_timelock::generate_fresh_preimage().unwrap();
        let spec = crate::pq_timelock::build_pq_inheritance_vault_with_secrets(
            &owner_pk,
            owner_pre,
            &heir_pk,
            sha256(&heir_pre),
            Some(heir_pre),
            10,
            Network::Regtest,
        )
        .unwrap();
        tl.vaults.push(crate::pq_timelock::PqTimelockVaultRecord {
            kind: crate::pq_timelock::PqTimelockVaultKind::Inheritance,
            address: spec.address.clone(),
            label: None,
            redeem_script_hex: crate::ssp::hex_encode(&spec.redeem_script),
            locktime: spec.locktime,
            locktime_kind: spec.locktime_kind,
            creation_height: None,
            delay_blocks: None,
            immediate_pubkey_hex: crate::ssp::hex_encode(&spec.owner_pubkey),
            immediate_commit_hex: crate::ssp::hex_encode(&spec.owner_commit),
            immediate_privkey_wif: Some(crate::pq_timelock::encode_secret_key_wif(
                &owner_sk,
                Network::Regtest,
            )),
            immediate_preimage_hex: Some(crate::ssp::hex_encode(&owner_pre)),
            delayed_pubkey_hex: crate::ssp::hex_encode(&spec.heir_pubkey),
            delayed_commit_hex: crate::ssp::hex_encode(&spec.heir_commit),
            delayed_privkey_wif: None,
            delayed_preimage_hex: None,
            created_at: 1,
            archived: false,
            spent_txid: None,
            spent_branch: None,
            pending_spend_txid: None,
            pending_spend_branch: None,
        });
        tl.save_with_wallet(&dir2, &w2).unwrap();

        const ABANDON_ART: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
        let _ = w2
            .restore_from_hd_mnemonic(ABANDON_ART, "", 0, 20, true)
            .unwrap();
        let before_del = w2.find_unencrypted_pre_restore_backups();
        assert!(before_del
            .iter()
            .any(|n| n.starts_with("wallet-pre-restore-")));
        assert!(before_del.iter().any(|n| n.ends_with("-pq_vault.json")));
        assert!(before_del.iter().any(|n| n.ends_with("-ssp_vault.json")));
        assert!(before_del
            .iter()
            .any(|n| n.ends_with("-pq_timelock_vaults.json")));

        // Delete the wallet .dat backup: plaintext sidecar backups must still be detected!
        for name in before_del
            .iter()
            .filter(|n| n.starts_with("wallet-pre-restore-"))
        {
            fs::remove_file(dir2.join("backups").join(name)).unwrap();
        }
        w2.encryptwallet("strong-r2-n5-passphrase").unwrap();
        let remaining = w2.find_unencrypted_pre_restore_backups();
        assert_eq!(remaining.len(), 3);
        assert!(remaining.iter().any(|n| n.ends_with("-pq_vault.json")));
        assert!(remaining.iter().any(|n| n.ends_with("-ssp_vault.json")));
        assert!(remaining
            .iter()
            .any(|n| n.ends_with("-pq_timelock_vaults.json")));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn legacy_wallet_encrypt_and_upgrade_initialize_hd_seed_preserving_keys_and_sidecars() {
        // Part 1: Already-encrypted legacy pre-0.2.0 wallet (no HD seed) upgraded via
        // `upgrade_legacy_to_hd_seed`.
        let dir1 = temp_data_dir("fluxd-wallet-legacy-hd-upgrade");
        fs::create_dir_all(&dir1).unwrap();
        let mut w1 = Wallet::load_or_create(&dir1, Network::Regtest).unwrap();
        // Strip HD state to simulate a pre-0.2.0 wallet, generate legacy t1 + za keys, and encrypt
        // into an encrypted legacy wallet with no HD seed.
        w1.hd_seed = None;
        w1.hd_meta = None;
        let legacy_t1 = w1.generate_new_address(true).unwrap();
        let legacy_t2 = w1.generate_new_address(true).unwrap();
        let legacy_t1_wif = w1.dump_wif_for_address(&legacy_t1).unwrap().unwrap();
        let legacy_t2_wif = w1.dump_wif_for_address(&legacy_t2).unwrap().unwrap();
        let legacy_z = w1.generate_new_sapling_address_bytes().unwrap();
        let legacy_z_extsk = w1.sapling_extsk_for_address(&legacy_z).unwrap().unwrap();
        w1.save().unwrap();

        // Create empty PQ vault and unpaired SSP vault sidecars.
        let pq_empty =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir1, &w1).unwrap();
        pq_empty.save_with_wallet(&dir1, &w1).unwrap();
        let ssp_unpaired =
            crate::ssp::SspVaultState::load_or_create_with_wallet(&dir1, None, &w1).unwrap();
        ssp_unpaired.save_with_wallet(&dir1, &w1).unwrap();

        // Encrypt, unlock, then simulate an encrypted pre-0.2.0 wallet that still has hd_seed=None
        // (e.g., encrypted on 0.1.x before v0.2.0 upgraded it).
        w1.encryptwallet("strong-legacy-up-1").unwrap();
        w1.walletpassphrase("strong-legacy-up-1", 600).unwrap();
        w1.hd_seed = None;
        w1.hd_meta = None;
        w1.imported_key_hashes.clear();
        w1.save().unwrap();
        // Also clear hd_fingerprint_hex on empty sidecars to simulate legacy sidecars.
        {
            let mut pq =
                crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir1, &w1).unwrap();
            pq.hd_fingerprint_hex = None;
            pq.save_with_wallet(&dir1, &w1).unwrap();
            let mut ssp = crate::ssp::SspVaultState::load_unsealed_with_wallet(&dir1, &w1)
                .unwrap()
                .unwrap();
            ssp.hd_fingerprint_hex = None;
            ssp.save_with_wallet(&dir1, &w1).unwrap();
        }
        w1.walletlock().unwrap();
        assert!(!w1.has_hd_seed());
        // Locked wallet must refuse upgrade.
        assert!(w1.upgrade_legacy_to_hd_seed().is_err());

        w1.walletpassphrase("strong-legacy-up-1", 600).unwrap();
        let summary = w1
            .upgrade_legacy_to_hd_seed()
            .expect("upgrade encrypted legacy wallet to HD");
        assert!(summary
            .backup_path
            .as_deref()
            .is_some_and(|p| p.contains("wallet-pre-hd-upgrade-")));
        assert_eq!(summary.legacy_transparent_keys_preserved, 2);
        assert!(summary.legacy_sapling_keys_preserved >= 1);
        assert!(summary.keypool_keys_derived >= DEFAULT_KEYPOOL_SIZE);
        assert!(w1.has_hd_seed());
        assert!(w1.imported_key_count() >= 2);
        let (mnemonic, meta) = w1
            .export_hd_mnemonic(false)
            .expect("export new 24-word seed");
        assert_eq!(mnemonic.split_whitespace().count(), 24);
        assert_eq!(meta.fingerprint_hex(), summary.fingerprint);
        assert!(!meta.seed_backed_up);
        // Existing keys preserved 100%.
        assert_eq!(
            w1.dump_wif_for_address(&legacy_t1).unwrap().as_deref(),
            Some(legacy_t1_wif.as_str())
        );
        assert_eq!(
            w1.dump_wif_for_address(&legacy_t2).unwrap().as_deref(),
            Some(legacy_t2_wif.as_str())
        );
        assert_eq!(
            w1.sapling_extsk_for_address(&legacy_z).unwrap(),
            Some(legacy_z_extsk)
        );
        // HD Sapling account 0 placed at index 0 for future locked z_getnewaddress.
        let expected_hd_z = w1
            .hd_seed
            .as_ref()
            .unwrap()
            .derive_sapling_extsk(0)
            .unwrap();
        assert_eq!(w1.sapling_keys[0].extsk, Some(*expected_hd_z));
        // Empty PQ and unpaired SSP sidecars realigned to new HD seed & still sealed/MAC-valid.
        let pq_after =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir1, &w1).unwrap();
        assert_eq!(
            pq_after.hd_fingerprint_hex.as_deref(),
            Some(summary.fingerprint.as_str())
        );
        let ssp_after = crate::ssp::SspVaultState::load_unsealed_with_wallet(&dir1, &w1)
            .unwrap()
            .unwrap();
        assert_eq!(
            ssp_after.hd_fingerprint_hex.as_deref(),
            Some(summary.fingerprint.as_str())
        );
        // Second upgrade attempt rejected.
        assert!(w1.upgrade_legacy_to_hd_seed().is_err());

        // Reload from disk and unlock cleanly with zero integrity alert.
        w1.walletlock().unwrap();
        drop(w1);
        let mut reloaded = Wallet::load_or_create(&dir1, Network::Regtest).unwrap();
        reloaded
            .walletpassphrase("strong-legacy-up-1", 600)
            .unwrap();
        assert!(reloaded.integrity_alert().is_none());
        assert_eq!(
            reloaded.hd_fingerprint_hex().as_deref(),
            Some(summary.fingerprint.as_str())
        );

        // Part 2: Unencrypted legacy pre-0.2.0 wallet encrypted via `encryptwallet` automatically
        // gets a fresh 24-word HD seed, marks existing keys standalone, preserves populated PQ
        // vaults, and aligns empty/unpaired SSP sidecar.
        let dir2 = temp_data_dir("fluxd-wallet-legacy-encrypt-auto-hd");
        fs::create_dir_all(&dir2).unwrap();
        let mut w2 = Wallet::load_or_create(&dir2, Network::Regtest).unwrap();
        w2.hd_seed = None;
        w2.hd_meta = None;
        let old_t = w2.generate_new_address(true).unwrap();
        let old_t_wif = w2.dump_wif_for_address(&old_t).unwrap().unwrap();
        w2.save().unwrap();

        let mut pq_pop =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir2, &w2).unwrap();
        let orig_pq_seed = pq_pop.master_seed_hex.clone();
        let _ = pq_pop
            .allocate_deterministic_single(Network::Regtest, 1)
            .unwrap();
        pq_pop.save_with_wallet(&dir2, &w2).unwrap();
        let ssp_empty =
            crate::ssp::SspVaultState::load_or_create_with_wallet(&dir2, None, &w2).unwrap();
        ssp_empty.save_with_wallet(&dir2, &w2).unwrap();

        w2.encryptwallet("strong-legacy-enc-2").unwrap();
        w2.walletpassphrase("strong-legacy-enc-2", 600).unwrap();
        assert!(w2.has_hd_seed());
        let (mnemonic2, meta2) = w2
            .export_hd_mnemonic(false)
            .expect("auto HD seed on encrypt");
        assert_eq!(mnemonic2.split_whitespace().count(), 24);
        assert_eq!(
            w2.dump_wif_for_address(&old_t).unwrap().as_deref(),
            Some(old_t_wif.as_str())
        );
        assert!(w2.imported_key_count() >= 1);
        let pq_post =
            crate::pq_vault::PqVaultStore::load_or_create_with_wallet(&dir2, &w2).unwrap();
        assert_eq!(
            pq_post.master_seed_hex, orig_pq_seed,
            "populated legacy PQ vault must not be overwritten during encryptwallet"
        );
        let ssp_post = crate::ssp::SspVaultState::load_unsealed_with_wallet(&dir2, &w2)
            .unwrap()
            .unwrap();
        assert_eq!(
            ssp_post.hd_fingerprint_hex.as_deref(),
            Some(meta2.fingerprint_hex().as_str()),
            "unpaired legacy SSP sidecar must align to the new HD seed during encryptwallet"
        );

        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn walletpassphrase_zero_disables_autolock_and_manual_lock_scrubs_keys() {
        let dir = temp_data_dir("fluxd-wallet-no-autolock");
        fs::create_dir_all(&dir).unwrap();
        let mut wallet = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        wallet
            .encryptwallet("strong-no-autolock-pass-1")
            .expect("encryptwallet");

        // Unlock with timeout = 0 disables auto-lock via sentinel value.
        wallet
            .walletpassphrase("strong-no-autolock-pass-1", 0)
            .expect("unlock with timeout 0");
        assert_eq!(wallet.unlocked_until(), WALLET_UNLOCK_NO_TIMEOUT);
        assert!(wallet.require_unlocked_mut().is_ok());

        // lock_if_expired must NOT relock when unlocked_until == WALLET_UNLOCK_NO_TIMEOUT.
        wallet.lock_if_expired();
        assert_eq!(wallet.unlocked_until(), WALLET_UNLOCK_NO_TIMEOUT);
        assert!(wallet.require_unlocked_ref().is_ok());

        // Manual walletlock() still locks immediately and scrubs secrets.
        wallet.walletlock().expect("walletlock");
        assert_eq!(wallet.unlocked_until(), 0);
        assert!(matches!(
            wallet.require_unlocked_mut(),
            Err(WalletError::WalletLocked)
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_key_import_hardening_hd_preservation_watch_promotion_and_integrity_block() {
        let dir = temp_data_dir("fluxd-wallet-import-key-hardening");
        fs::create_dir_all(&dir).unwrap();
        let mut wallet = Wallet::load_or_create(&dir, Network::Regtest).unwrap();
        wallet
            .encryptwallet("strong-import-key-pass-1")
            .expect("encryptwallet");
        wallet
            .walletpassphrase("strong-import-key-pass-1", 0)
            .expect("unlock");
        assert!(wallet.has_hd_seed());
        let before_next_recv = wallet.hd_meta().unwrap().next_receive_index;
        let before_next_chg = wallet.hd_meta().unwrap().next_change_index;

        // Generate an external WIF + Sapling spending key from a separate wallet.
        let ext_dir = temp_data_dir("fluxd-wallet-import-key-ext");
        fs::create_dir_all(&ext_dir).unwrap();
        let mut ext_wallet = Wallet::load_or_create(&ext_dir, Network::Regtest).unwrap();
        let ext_t_addr = ext_wallet.generate_new_address(true).unwrap();
        let ext_wif = ext_wallet
            .dump_wif_for_address(&ext_t_addr)
            .unwrap()
            .unwrap();
        let ext_z_bytes = ext_wallet.generate_new_sapling_address_bytes().unwrap();
        let ext_hrp = Hrp::parse("zregtestsapling").unwrap();
        let ext_z_addr = bech32::encode::<Bech32>(ext_hrp, ext_z_bytes.as_slice()).unwrap();
        let ext_extsk = ext_wallet.sapling_keys[0].extsk.unwrap();
        let ext_zkey_hrp = Hrp::parse("secret-extended-key-regtest").unwrap();
        let ext_zkey = bech32::encode::<Bech32>(ext_zkey_hrp, ext_extsk.as_slice()).unwrap();

        // 1. Preview helper validates WIF and Sapling keys, catches wrong network, never leaks input.
        let p_wif = preview_private_key_address(&ext_wif, Network::Regtest).expect("preview wif");
        assert_eq!(p_wif.address, ext_t_addr);
        assert_eq!(
            p_wif.kind,
            ImportedKeyKind::TransparentWif { compressed: true }
        );
        let wrong_net_err = preview_private_key_address(&ext_wif, Network::Mainnet).unwrap_err();
        assert!(wrong_net_err.contains("wrong network"));
        assert!(!wrong_net_err.contains(&ext_wif[..6]));

        let p_z = preview_private_key_address(&ext_zkey, Network::Regtest).expect("preview zkey");
        assert_eq!(p_z.address, ext_z_addr);
        assert_eq!(p_z.kind, ImportedKeyKind::SaplingExtsk);
        let wrong_z_err = preview_private_key_address(&ext_zkey, Network::Mainnet).unwrap_err();
        assert!(wrong_z_err.contains("wrong network"));
        assert!(!wrong_z_err.contains("secret-extended-key"));

        // 2. Watch-only address is cleanly promoted when its WIF is imported (no duplicate watch).
        let ext_spk =
            fluxd_primitives::address_to_script_pubkey(&ext_t_addr, Network::Regtest).expect("spk");
        wallet
            .import_watch_script_pubkey(ext_spk.clone())
            .expect("watch");
        assert!(wallet.watch_scripts.contains(&ext_spk));
        let imported_t = wallet
            .import_wif_with_details(&ext_wif)
            .expect("import wif");
        assert!(imported_t.was_new);
        assert!(imported_t.is_imported_standalone);
        assert_eq!(imported_t.address, ext_t_addr);
        assert!(
            !wallet.watch_scripts.contains(&ext_spk),
            "importing WIF must promote and remove duplicate watch-only entry"
        );
        assert_eq!(wallet.imported_key_count(), 1);
        let t_infos = wallet.transparent_address_infos().unwrap();
        let imp_row = t_infos
            .iter()
            .find(|r| r.address == ext_t_addr)
            .expect("imported t row");
        assert!(imp_row.is_imported);

        // 3. Re-importing same WIF is idempotent.
        let again = wallet.import_wif_with_details(&ext_wif).expect("re-import");
        assert!(!again.was_new);

        // 4. HD derivation remains primary: new receive & change addresses still advance HD indices
        //    and are NOT flagged as imported standalone.
        let hd_recv = wallet.generate_new_address(true).unwrap();
        let hd_chg = wallet.generate_new_change_address(true).unwrap();
        assert!(wallet.hd_meta().unwrap().next_receive_index >= before_next_recv);
        assert!(wallet.hd_meta().unwrap().next_change_index > before_next_chg);
        let t_infos_after = wallet.transparent_address_infos().unwrap();
        assert!(
            !t_infos_after
                .iter()
                .find(|r| r.address == hd_recv)
                .unwrap()
                .is_imported
        );
        assert!(
            !t_infos_after
                .iter()
                .find(|r| r.address == hd_chg)
                .unwrap()
                .is_imported
        );

        // 5. Importing a standalone Sapling spending key preserves HD account 0 at index 0,
        //    increments imported_key_count, and flags it in sapling_address_infos.
        let imported_z = wallet
            .import_sapling_spending_key_str(&ext_zkey)
            .expect("import zkey");
        assert!(imported_z.was_new);
        assert!(imported_z.is_imported_standalone);
        assert_eq!(imported_z.address, ext_z_addr);
        assert_eq!(wallet.imported_sapling_key_count(), 1);
        assert_eq!(wallet.imported_key_count(), 2);
        let z_infos = wallet.sapling_address_infos().unwrap();
        assert!(
            z_infos
                .iter()
                .find(|r| r.address == ext_z_addr)
                .expect("imported z row")
                .is_imported
        );

        // 6. Active integrity alert hard-blocks both WIF and Sapling private key imports.
        wallet.set_integrity_alert("simulated sidecar tamper".to_string());
        assert!(wallet.import_wif_with_details(&ext_wif).is_err());
        assert!(wallet.import_sapling_spending_key_str(&ext_zkey).is_err());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&ext_dir);
    }
}
