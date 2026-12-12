//! Pure-Rust 2-of-2 Mobile Multisig (SSP-Compatible) & BIP 32/48 Engine.
//!
//! Independent clean-room Rust implementation wire-compatible with the SSP Key / SSP Relay
//! protocol (not affiliated with or endorsed by InFlux Technologies Limited):
//! - Standard BIP 32 hierarchical deterministic key derivation (`xprv`/`xpub`, `0x0488ADE4`/`0x0488B21E`)
//! - BIP 48 identity chain (`m/48'/0'/0'/2'`, `btc` P2WSH `wkIdentity` at `/10/0`, single-sig P2PKH `walletIdentity`)
//! - BIP 48 Flux chain (`m/48'/19167'/0'/0'`, lexicographically sorted 2-of-2 P2SH `t3...` at `/0/{idx}` and `/1/{idx}`)
//! - Compatible QR payloads (`btc:<xpub>`, `flux:<xpub>`, `flux:0-0:<partial_tx_hex>`)
//! - Compatible RA-4 Bitcoin signed-message relay authentication (`\x18Bitcoin Signed Message:\n`)
//! - Persistent `0o600` vault store (`ssp_vault.json`) for 2-of-2 pairing + PQ 1-of-1 & 2-of-2 vault records.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use bech32::Hrp;
use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_primitives::address::script_pubkey_to_address;
use fluxd_primitives::encoding::Encoder;
use fluxd_primitives::hash::{hash160, sha256, sha256d};
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{verify_script, STANDARD_SCRIPT_VERIFY_FLAGS};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
use secp256k1::ecdsa::{RecoverableSignature, RecoveryId};
use secp256k1::{Message, PublicKey, Scalar, Secp256k1, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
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

/// If `ssp_vault.json` exists on disk with no received pairing keys or migrated PQ vaults,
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

const BIP32_MAINNET_XPUB: [u8; 4] = [0x04, 0x88, 0xb2, 0x1e];
const HARDENED_BIT: u32 = 0x8000_0000;
const BTC_MSG_PREFIX: &[u8] = b"\x18Bitcoin Signed Message:\n";

const OP_0: u8 = 0x00;
const OP_2: u8 = 0x52;
const OP_EQUAL: u8 = 0x87;
const OP_HASH160: u8 = 0xa9;
const OP_CHECKMULTISIG: u8 = 0xae;
const OP_PUSHDATA1: u8 = 0x4c;

// ---------------------------------------------------------------------------
// Pure-Rust Base58Check (for BIP 32 xpub and Bitcoin P2PKH walletIdentity)
// ---------------------------------------------------------------------------

const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

pub fn base58check_encode(payload: &[u8]) -> String {
    let checksum = sha256d(payload);
    let mut data = Vec::with_capacity(payload.len() + 4);
    data.extend_from_slice(payload);
    data.extend_from_slice(&checksum[..4]);

    let leading_zeros = data.iter().take_while(|&&b| b == 0).count();
    let mut digits: Vec<u8> = Vec::with_capacity(data.len() * 138 / 100 + 1);
    for &byte in &data {
        let mut carry = u32::from(byte);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }

    let mut out = String::with_capacity(leading_zeros + digits.len());
    for _ in 0..leading_zeros {
        out.push('1');
    }
    for &d in digits.iter().rev() {
        out.push(BASE58_ALPHABET[d as usize] as char);
    }
    out
}

pub fn base58check_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut bytes: Vec<u8> = Vec::new();
    for ch in input.bytes() {
        let Some(val) = BASE58_ALPHABET.iter().position(|&c| c == ch) else {
            return Err("invalid base58 character".to_string());
        };
        let mut carry = val as u32;
        for b in &mut bytes {
            carry += u32::from(*b) * 58;
            *b = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let leading_zeros = input.bytes().take_while(|&c| c == b'1').count();
    let mut full = vec![0u8; leading_zeros];
    full.extend(bytes.into_iter().rev());
    if full.len() < 4 {
        return Err("base58check payload too short".to_string());
    }
    let split = full.len() - 4;
    let payload = &full[..split];
    let checksum = &full[split..];
    let expected = sha256d(payload);
    if checksum != &expected[..4] {
        return Err("invalid base58check checksum".to_string());
    }
    Ok(payload.to_vec())
}

// ---------------------------------------------------------------------------
// Pure-Rust HMAC-SHA512 + BIP 32 Extended Keys
// ---------------------------------------------------------------------------

fn hmac_sha512(key: &[u8], data: &[u8]) -> [u8; 64] {
    const BLOCK_SIZE: usize = 128;
    let mut k_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha512::digest(key);
        k_block[..64].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha512::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha512::new();
    outer.update(opad);
    outer.update(inner_hash);
    let outer_hash = outer.finalize();

    k_block.zeroize();
    ipad.zeroize();
    opad.zeroize();

    let mut out = [0u8; 64];
    out.copy_from_slice(&outer_hash);
    out
}

#[derive(Clone)]
pub struct ExtendedPrivKey {
    depth: u8,
    parent_fingerprint: [u8; 4],
    child_number: u32,
    chain_code: [u8; 32],
    secret: [u8; 32],
}

impl Drop for ExtendedPrivKey {
    fn drop(&mut self) {
        self.chain_code.zeroize();
        self.secret.zeroize();
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtendedPubKey {
    pub depth: u8,
    pub parent_fingerprint: [u8; 4],
    pub child_number: u32,
    pub chain_code: [u8; 32],
    pub pubkey: [u8; 33],
}

impl ExtendedPrivKey {
    pub fn from_seed(seed: &[u8]) -> Result<Self, String> {
        let mut i = hmac_sha512(b"Bitcoin seed", seed);
        let mut secret = [0u8; 32];
        let mut chain_code = [0u8; 32];
        secret.copy_from_slice(&i[..32]);
        chain_code.copy_from_slice(&i[32..]);
        i.zeroize();
        SecretKey::from_slice(&secret).map_err(|_| "invalid BIP32 master secret".to_string())?;
        Ok(Self {
            depth: 0,
            parent_fingerprint: [0u8; 4],
            child_number: 0,
            chain_code,
            secret,
        })
    }

    pub fn secret_key(&self) -> Result<SecretKey, String> {
        SecretKey::from_slice(&self.secret).map_err(|_| "invalid BIP32 secret".to_string())
    }

    pub fn public_key_bytes(&self) -> Result<[u8; 33], String> {
        let secp = crate::crypto_rng::randomized_secp();
        let sk = self.secret_key()?;
        Ok(PublicKey::from_secret_key(secp, &sk).serialize())
    }

    pub fn to_xpub(&self) -> Result<ExtendedPubKey, String> {
        Ok(ExtendedPubKey {
            depth: self.depth,
            parent_fingerprint: self.parent_fingerprint,
            child_number: self.child_number,
            chain_code: self.chain_code,
            pubkey: self.public_key_bytes()?,
        })
    }

    pub fn derive_child(&self, index: u32) -> Result<Self, String> {
        let secp = crate::crypto_rng::randomized_secp();
        let parent_sk = self.secret_key()?;
        let parent_pk = PublicKey::from_secret_key(secp, &parent_sk).serialize();
        let fp = hash160(&parent_pk);

        let mut data = [0u8; 37];
        if (index & HARDENED_BIT) != 0 {
            data[0] = 0x00;
            data[1..33].copy_from_slice(&self.secret);
        } else {
            data[0..33].copy_from_slice(&parent_pk);
        }
        data[33..37].copy_from_slice(&index.to_be_bytes());

        let mut i = hmac_sha512(&self.chain_code, &data);
        data.zeroize();

        let mut il = [0u8; 32];
        let mut ir = [0u8; 32];
        il.copy_from_slice(&i[..32]);
        ir.copy_from_slice(&i[32..]);
        i.zeroize();

        let tweak = Scalar::from_be_bytes(il).map_err(|_| "invalid BIP32 child scalar")?;
        let child_sk = parent_sk
            .add_tweak(&tweak)
            .map_err(|_| "invalid BIP32 child key")?;
        il.zeroize();

        let mut parent_fp = [0u8; 4];
        parent_fp.copy_from_slice(&fp[..4]);

        Ok(Self {
            depth: self.depth.checked_add(1).ok_or("BIP32 depth overflow")?,
            parent_fingerprint: parent_fp,
            child_number: index,
            chain_code: ir,
            secret: child_sk.secret_bytes(),
        })
    }

    pub fn derive_path(&self, path: &str) -> Result<Self, String> {
        let trimmed = path.trim();
        let rest = trimmed
            .strip_prefix("m/")
            .or_else(|| trimmed.strip_prefix("M/"))
            .unwrap_or(trimmed);
        if rest.is_empty() || rest == "m" || rest == "M" {
            return Ok(self.clone());
        }
        let mut cur = self.clone();
        for seg in rest.split('/') {
            let hardened = seg.ends_with('\'') || seg.ends_with('h') || seg.ends_with('H');
            let num_str = if hardened { &seg[..seg.len() - 1] } else { seg };
            let idx = num_str
                .parse::<u32>()
                .map_err(|_| format!("invalid BIP32 path segment '{seg}'"))?;
            if idx >= HARDENED_BIT {
                return Err("BIP32 index out of range".to_string());
            }
            let child_num = if hardened { idx | HARDENED_BIT } else { idx };
            cur = cur.derive_child(child_num)?;
        }
        Ok(cur)
    }
}

impl ExtendedPubKey {
    pub fn to_base58(&self) -> String {
        let mut raw = [0u8; 78];
        raw[0..4].copy_from_slice(&BIP32_MAINNET_XPUB);
        raw[4] = self.depth;
        raw[5..9].copy_from_slice(&self.parent_fingerprint);
        raw[9..13].copy_from_slice(&self.child_number.to_be_bytes());
        raw[13..45].copy_from_slice(&self.chain_code);
        raw[45..78].copy_from_slice(&self.pubkey);
        base58check_encode(&raw)
    }

    pub fn from_base58(encoded: &str) -> Result<Self, String> {
        let raw = base58check_decode(encoded.trim())?;
        if raw.len() != 78 {
            return Err(format!("invalid xpub length {} (expected 78)", raw.len()));
        }
        let mut parent_fingerprint = [0u8; 4];
        parent_fingerprint.copy_from_slice(&raw[5..9]);
        let child_number = u32::from_be_bytes([raw[9], raw[10], raw[11], raw[12]]);
        let mut chain_code = [0u8; 32];
        chain_code.copy_from_slice(&raw[13..45]);
        let mut pubkey = [0u8; 33];
        pubkey.copy_from_slice(&raw[45..78]);
        PublicKey::from_slice(&pubkey).map_err(|_| "invalid compressed pubkey in xpub")?;
        Ok(Self {
            depth: raw[4],
            parent_fingerprint,
            child_number,
            chain_code,
            pubkey,
        })
    }

    pub fn derive_child(&self, index: u32) -> Result<Self, String> {
        if (index & HARDENED_BIT) != 0 {
            return Err("cannot derive hardened child from xpub".to_string());
        }
        let secp = Secp256k1::new();
        let parent_pk = PublicKey::from_slice(&self.pubkey).map_err(|_| "invalid parent pubkey")?;
        let fp = hash160(&self.pubkey);

        let mut data = [0u8; 37];
        data[0..33].copy_from_slice(&self.pubkey);
        data[33..37].copy_from_slice(&index.to_be_bytes());

        let mut i = hmac_sha512(&self.chain_code, &data);
        let mut il = [0u8; 32];
        let mut ir = [0u8; 32];
        il.copy_from_slice(&i[..32]);
        ir.copy_from_slice(&i[32..]);
        i.zeroize();

        let tweak = Scalar::from_be_bytes(il).map_err(|_| "invalid BIP32 pubkey scalar")?;
        let child_pk = parent_pk
            .add_exp_tweak(&secp, &tweak)
            .map_err(|_| "invalid BIP32 child pubkey")?;
        il.zeroize();

        let mut parent_fp = [0u8; 4];
        parent_fp.copy_from_slice(&fp[..4]);

        Ok(Self {
            depth: self.depth.checked_add(1).ok_or("BIP32 depth overflow")?,
            parent_fingerprint: parent_fp,
            child_number: index,
            chain_code: ir,
            pubkey: child_pk.serialize(),
        })
    }
}

// ---------------------------------------------------------------------------
// SSP Identities, Addresses & Flux 2-of-2 P2SH Multisig
// ---------------------------------------------------------------------------

/// Bitcoin P2PKH address (`1...`) used as SSP single-sig `walletIdentity` (`m/48'/0'/0'/2'/10/0`).
pub fn btc_p2pkh_address(pubkey: &[u8; 33]) -> String {
    let h = hash160(pubkey);
    let mut payload = [0u8; 21];
    payload[0] = 0x00;
    payload[1..21].copy_from_slice(&h);
    base58check_encode(&payload)
}

/// Builds the canonical sorted 2-of-2 bare multisig script:
/// `OP_2 <sorted_pk1> <sorted_pk2> OP_2 OP_CHECKMULTISIG` (71 bytes).
pub fn build_sorted_2of2_script(pk_a: &[u8; 33], pk_b: &[u8; 33]) -> Result<Vec<u8>, String> {
    if pk_a == pk_b {
        return Err("2-of-2 multisig requires two distinct pubkeys".to_string());
    }
    PublicKey::from_slice(pk_a).map_err(|_| "invalid compressed pubkey A")?;
    PublicKey::from_slice(pk_b).map_err(|_| "invalid compressed pubkey B")?;
    let (pk1, pk2) = if pk_a < pk_b {
        (pk_a, pk_b)
    } else {
        (pk_b, pk_a)
    };
    let mut script = Vec::with_capacity(71);
    script.push(OP_2);
    script.push(0x21);
    script.extend_from_slice(pk1);
    script.push(0x21);
    script.extend_from_slice(pk2);
    script.push(OP_2);
    script.push(OP_CHECKMULTISIG);
    Ok(script)
}

/// Encodes a Bitcoin native SegWit v0 P2WSH address (`bc1q...`) from a witness script.
/// Matches SSP's `wkIdentity` (`generateMultisigAddress(btc_xpub1, btc_xpub2, 10, 0, 'btc')`).
pub fn btc_p2wsh_address(witness_script: &[u8]) -> Result<String, String> {
    let program = sha256(witness_script);
    let hrp = Hrp::parse("bc").map_err(|_| "invalid bc hrp")?;
    bech32::segwit::encode_v0(hrp, &program).map_err(|e| format!("p2wsh encode failed: {e}"))
}

/// Derived SSP 2-of-2 Flux P2SH multisig address (`t3...`) + 71-byte redeem script.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SspFluxAddress {
    pub type_index: u32,
    pub address_index: u32,
    pub address: String,
    pub script_pubkey: Vec<u8>,
    pub redeem_script: Vec<u8>,
    pub pubkeys_sorted: [[u8; 33]; 2],
}

pub fn derive_ssp_flux_address(
    wallet_flux_xpub: &ExtendedPubKey,
    key_flux_xpub: &ExtendedPubKey,
    type_index: u32,
    address_index: u32,
    network: Network,
) -> Result<SspFluxAddress, String> {
    let pk1 = wallet_flux_xpub
        .derive_child(type_index)?
        .derive_child(address_index)?
        .pubkey;
    let pk2 = key_flux_xpub
        .derive_child(type_index)?
        .derive_child(address_index)?
        .pubkey;
    let redeem_script = build_sorted_2of2_script(&pk1, &pk2)?;
    let h = hash160(&redeem_script);
    let mut script_pubkey = Vec::with_capacity(23);
    script_pubkey.push(OP_HASH160);
    script_pubkey.push(0x14);
    script_pubkey.extend_from_slice(&h);
    script_pubkey.push(OP_EQUAL);
    let address = script_pubkey_to_address(&script_pubkey, network)
        .ok_or_else(|| "failed to encode SSP Flux P2SH address".to_string())?;
    let pubkeys_sorted = if pk1 < pk2 { [pk1, pk2] } else { [pk2, pk1] };
    Ok(SspFluxAddress {
        type_index,
        address_index,
        address,
        script_pubkey,
        redeem_script,
        pubkeys_sorted,
    })
}

/// Derives `(wk_identity, wk_witness_script)` for a paired SSP Wallet + SSP Key pair.
pub fn derive_ssp_wk_identity(
    wallet_btc_xpub: &ExtendedPubKey,
    key_btc_xpub: &ExtendedPubKey,
) -> Result<(String, Vec<u8>), String> {
    let pk1 = wallet_btc_xpub.derive_child(10)?.derive_child(0)?.pubkey;
    let pk2 = key_btc_xpub.derive_child(10)?.derive_child(0)?.pubkey;
    let witness_script = build_sorted_2of2_script(&pk1, &pk2)?;
    let wk_identity = btc_p2wsh_address(&witness_script)?;
    Ok((wk_identity, witness_script))
}

/// SSP chain identifier string used in QR codes and relay payloads.
pub fn ssp_flux_chain_id(network: Network) -> &'static str {
    match network {
        Network::Mainnet => "flux",
        Network::Testnet | Network::Regtest => "fluxTestnet",
    }
}

// ---------------------------------------------------------------------------
// SSP Relay RA-4 Bitcoin Signed-Message Auth
// ---------------------------------------------------------------------------

pub fn btc_message_hash(message: &str) -> Hash256 {
    let msg_bytes = message.as_bytes();
    let mut enc = Encoder::new();
    enc.write_bytes(BTC_MSG_PREFIX);
    enc.write_varint(msg_bytes.len() as u64);
    enc.write_bytes(msg_bytes);
    sha256d(&enc.into_inner())
}

/// Signs `message` with standard Bitcoin signed-message compact recoverable ECDSA (base64).
/// Matches `ssp-wallet/src/lib/relayAuth.ts::signMessage` (`chain = 'btc'`, compressed).
pub fn sign_btc_message(message: &str, secret: &SecretKey) -> String {
    let digest = btc_message_hash(message);
    let msg = Message::from_digest(digest);
    let sig = crate::crypto_rng::sign_ecdsa_recoverable_hedged_or_rfc6979(&msg, secret);
    let (rec_id, compact) = sig.serialize_compact();
    let header = 27u8 + 4u8 + (rec_id.to_i32() as u8); // compressed key flag (+4)
    let mut out = [0u8; 65];
    out[0] = header;
    out[1..65].copy_from_slice(&compact);
    BASE64_STANDARD.encode(out)
}

/// Signs `message` with Flux/ZelCash signed-message compact recoverable ECDSA (base64, compressed).
/// Uses `fluxd_script::message::signed_message_hash` (`\x18Zelcash Signed Message:\n`), matching
/// Fusion Parallel Asset claim signatures in SSP Wallet.
pub fn sign_flux_message(message: &str, secret: &SecretKey) -> String {
    let digest = fluxd_script::message::signed_message_hash(message.as_bytes());
    let msg = Message::from_digest(digest);
    let sig = crate::crypto_rng::sign_ecdsa_recoverable_hedged_or_rfc6979(&msg, secret);
    let (rec_id, compact) = sig.serialize_compact();
    let header = 27u8 + 4u8 + (rec_id.to_i32() as u8); // compressed key flag (+4)
    let mut out = [0u8; 65];
    out[0] = header;
    out[1..65].copy_from_slice(&compact);
    BASE64_STANDARD.encode(out)
}

/// Verifies a base64 Bitcoin signed message against `expected_pubkey` (33-byte compressed).
pub fn verify_btc_message(
    message: &str,
    signature_b64: &str,
    expected_pubkey: &[u8; 33],
) -> Result<(), String> {
    let raw = BASE64_STANDARD
        .decode(signature_b64.trim())
        .map_err(|_| "invalid base64 signature")?;
    if raw.len() != 65 {
        return Err("signature must be 65 bytes".to_string());
    }
    let header = raw[0];
    if !(27..=34).contains(&header) {
        return Err("invalid recoverable signature header".to_string());
    }
    let rec_id =
        RecoveryId::from_i32(((header - 27) & 3) as i32).map_err(|_| "invalid recovery id")?;
    let rec_sig = RecoverableSignature::from_compact(&raw[1..65], rec_id)
        .map_err(|_| "invalid compact sig")?;
    let secp = Secp256k1::new();
    let digest = btc_message_hash(message);
    let msg = Message::from_digest(digest);
    let recovered = secp
        .recover_ecdsa(&msg, &rec_sig)
        .map_err(|_| "ecdsa recovery failed")?;
    if recovered.serialize() != *expected_pubkey {
        return Err("signature public key mismatch".to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// SSP Flux 2-of-2 Partial Signing & Final Assembly
// ---------------------------------------------------------------------------

fn push_minimal(out: &mut Vec<u8>, data: &[u8]) -> Result<(), String> {
    if data.is_empty() {
        out.push(OP_0);
    } else if data.len() < 76 {
        out.push(data.len() as u8);
        out.extend_from_slice(data);
    } else if data.len() <= 255 {
        out.push(OP_PUSHDATA1);
        out.push(data.len() as u8);
        out.extend_from_slice(data);
    } else {
        return Err("script push > 255 bytes".to_string());
    }
    Ok(())
}

/// Parses a 71-byte `OP_2 <pk1> <pk2> OP_2 OP_CHECKMULTISIG` redeem script.
pub fn parse_2of2_redeem_script(script: &[u8]) -> Option<[[u8; 33]; 2]> {
    if script.len() != 71 {
        return None;
    }
    if script[0] != OP_2
        || script[1] != 0x21
        || script[35] != 0x21
        || script[69] != OP_2
        || script[70] != OP_CHECKMULTISIG
    {
        return None;
    }
    let mut pk1 = [0u8; 33];
    let mut pk2 = [0u8; 33];
    pk1.copy_from_slice(&script[2..35]);
    pk2.copy_from_slice(&script[36..69]);
    Some([pk1, pk2])
}

/// Signs input `input_index` with one party's key and writes a `utxo-lib`-compatible
/// partially-signed 2-of-2 P2SH `scriptSig` ready to send to `SSP Key` (via relay or QR).
pub fn sign_ssp_flux_partial_input(
    tx: &mut Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    secret_key: &SecretKey,
    redeem_script: &[u8],
) -> Result<([u8; 33], Vec<u8>), String> {
    if input_index >= tx.vin.len() {
        return Err("input index out of range".to_string());
    }
    let pubkeys = parse_2of2_redeem_script(redeem_script)
        .ok_or_else(|| "redeem script is not a canonical 2-of-2 multisig".to_string())?;
    let secp = crate::crypto_rng::randomized_secp();
    let signer_pk = PublicKey::from_secret_key(secp, secret_key).serialize();
    let slot = if signer_pk == pubkeys[0] {
        0usize
    } else if signer_pk == pubkeys[1] {
        1usize
    } else {
        return Err("signing key is not part of this 2-of-2 SSP multisig".to_string());
    };

    let sighash = signature_hash(
        tx,
        Some(input_index),
        redeem_script,
        amount,
        SighashType(SIGHASH_ALL),
        consensus_branch_id,
    )
    .map_err(|e| format!("failed to compute SSP sighash: {e}"))?;
    let msg = Message::from_digest(sighash);
    let mut sig = crate::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
    sig.normalize_s();
    let mut sig_bytes = sig.serialize_der().to_vec();
    sig_bytes.push(SIGHASH_ALL as u8);

    // Partial scriptSig (utxo-lib buildIncomplete convention):
    //   OP_0 <sig_or_OP_0_for_pk0> <sig_or_OP_0_for_pk1> <redeem_script>
    let mut script_sig = Vec::with_capacity(1 + sig_bytes.len() + redeem_script.len() + 6);
    script_sig.push(OP_0);
    if slot == 0 {
        push_minimal(&mut script_sig, &sig_bytes)?;
        script_sig.push(OP_0);
    } else {
        script_sig.push(OP_0);
        push_minimal(&mut script_sig, &sig_bytes)?;
    }
    push_minimal(&mut script_sig, redeem_script)?;
    tx.vin[input_index].script_sig = script_sig;

    Ok((signer_pk, sig_bytes))
}

/// Assembles a complete 2-of-2 SSP Flux P2SH `scriptSig` (`OP_0 <sig1> <sig2> <redeemScript>`)
/// and self-verifies it under `STANDARD_SCRIPT_VERIFY_FLAGS`.
pub fn assemble_ssp_flux_2of2_input(
    tx: &mut Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    sig_a: (&[u8; 33], &[u8]),
    sig_b: (&[u8; 33], &[u8]),
    redeem_script: &[u8],
) -> Result<(), String> {
    if input_index >= tx.vin.len() {
        return Err("input index out of range".to_string());
    }
    let pubkeys = parse_2of2_redeem_script(redeem_script)
        .ok_or_else(|| "redeem script is not a canonical 2-of-2 multisig".to_string())?;
    let (s1, s2) = if *sig_a.0 == pubkeys[0] && *sig_b.0 == pubkeys[1] {
        (sig_a.1, sig_b.1)
    } else if *sig_b.0 == pubkeys[0] && *sig_a.0 == pubkeys[1] {
        (sig_b.1, sig_a.1)
    } else {
        return Err("signatures do not cover both SSP 2-of-2 pubkeys".to_string());
    };

    let mut script_sig = Vec::with_capacity(1 + s1.len() + s2.len() + redeem_script.len() + 8);
    script_sig.push(OP_0);
    push_minimal(&mut script_sig, s1)?;
    push_minimal(&mut script_sig, s2)?;
    push_minimal(&mut script_sig, redeem_script)?;
    tx.vin[input_index].script_sig = script_sig;

    let h = hash160(redeem_script);
    let mut script_pubkey = Vec::with_capacity(23);
    script_pubkey.push(OP_HASH160);
    script_pubkey.push(0x14);
    script_pubkey.extend_from_slice(&h);
    script_pubkey.push(OP_EQUAL);

    verify_script(
        &tx.vin[input_index].script_sig,
        &script_pubkey,
        tx,
        input_index,
        amount,
        STANDARD_SCRIPT_VERIFY_FLAGS,
        consensus_branch_id,
    )
    .map_err(|e| format!("SSP 2-of-2 self-verification failed: {e:?}"))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Persistent SSP + Quantum Vault State (`<data_dir>/ssp_vault.json`, 0o600)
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

    /// Returns `true` if any remote co-signer xpub/identity or migrated PQ vault is stored (N6).
    pub fn has_any_pairing_data(&self) -> bool {
        self.key_btc_xpub.is_some()
            || self.key_flux_xpub.is_some()
            || self.wk_identity.is_some()
            || self.wk_witness_script_hex.is_some()
            || !self.pq_vaults.is_empty()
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

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode(input: &str) -> Result<Vec<u8>, String> {
    let s = input.trim();
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err("invalid hex digit".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::upgrades::{current_epoch_branch_id, UpgradeIndex};
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{TxIn, TxOut, SAPLING_VERSION_GROUP_ID};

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
