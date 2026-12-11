//! Unified BIP-39 / BIP-32 / BIP-44 / ZIP-32 / Domain-Separated PQ & SSP HD Seed Engine.
//!
//! Pure-Rust standard-library + existing workspace crypto (`sha2`, `secp256k1`, `sapling-crypto`,
//! `zip32`, `zeroize`) implementing:
//! - Standard BIP-39 24-word generation (`256-bit` OS CSPRNG entropy) and 12/15/18/21/24-word
//!   import with canonical PBKDF2-HMAC-SHA512 (2048 rounds) and optional ASCII 25th-word passphrase.
//! - Standard Flux BIP-44 transparent derivation (`m/44'/19167'/0'/{0,1}/i`, compressed P2PKH),
//!   skipping invalid BIP-32 child tweaks per specification.
//! - Standard Flux ZIP-32 Sapling derivation (`m/32'/19167'/0'`) from the same 64-byte BIP-39 seed.
//! - One-way domain-separated Post Quantum Hash Vault sub-seed (`HMAC-SHA512("fluxd-rust:hd-v1:pq-vault", seed)[..32]`).
//! - BIP-48 co-signer seed derivation (`m/48'/0'/0'/2'` and `m/48'/19167'/0'/0'`) for 2-of-2 SSP pairing.
//! - Constant-time HMAC-SHA256 helper for authenticated wallet header & sidecar integrity MACs.

use fluxd_primitives::hash::hash160;
use sapling_crypto::zip32::ExtendedSpendingKey;
use secp256k1::{PublicKey, Scalar, SecretKey};
use sha2::{Digest, Sha256, Sha512};
use zeroize::{Zeroize, Zeroizing};
use zip32::ChildIndex;

/// SLIP-44 coin type registered for Flux (ZelCash).
pub const FLUX_SLIP44_COIN_TYPE: u32 = 19167;

/// BIP-39 PBKDF2-HMAC-SHA512 iteration count per specification.
const BIP39_PBKDF2_ROUNDS: u32 = 2048;

/// Canonical scheme identifier for standard BIP-39 + PBKDF2-HMAC-SHA512 HD seeds.
pub const HD_SCHEME_BIP39_V1: u8 = 1;

/// Default BIP-44 transparent gap limit for seed recovery.
pub const DEFAULT_HD_GAP_LIMIT: u32 = 20;

/// Maximum BIP-44 gap limit allowed on RPC/CLI recovery requests.
pub const MAX_HD_GAP_LIMIT: u32 = 1_000;

/// Maximum valid non-hardened BIP-32 child index (`2^31 - 1`).
pub const MAX_UNHARDENED_HD_INDEX: u32 = HARDENED_BIT - 1;

const HARDENED_BIT: u32 = 0x8000_0000;

/// Pure-Rust HMAC-SHA256 with automatic key-block and pad zeroization.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k_block = Zeroizing::new([0u8; BLOCK_SIZE]);
    if key.len() > BLOCK_SIZE {
        let mut hashed: [u8; 32] = Sha256::digest(key).into();
        k_block[..32].copy_from_slice(&hashed);
        hashed.zeroize();
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = Zeroizing::new([0x36u8; BLOCK_SIZE]);
    let mut opad = Zeroizing::new([0x5cu8; BLOCK_SIZE]);
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad.as_slice());
    inner.update(data);
    let mut inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad.as_slice());
    outer.update(inner_hash);
    let out: [u8; 32] = outer.finalize().into();
    inner_hash.zeroize();
    out
}

/// Constant-time 32-byte MAC equality check.
pub fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Pure-Rust HMAC-SHA512 with automatic key-block and pad zeroization.
pub fn hmac_sha512(key: &[u8], data: &[u8]) -> Zeroizing<[u8; 64]> {
    const BLOCK_SIZE: usize = 128;
    let mut k_block = Zeroizing::new([0u8; BLOCK_SIZE]);
    if key.len() > BLOCK_SIZE {
        let mut hashed: [u8; 64] = Sha512::digest(key).into();
        k_block[..64].copy_from_slice(&hashed);
        hashed.zeroize();
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = Zeroizing::new([0x36u8; BLOCK_SIZE]);
    let mut opad = Zeroizing::new([0x5cu8; BLOCK_SIZE]);
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha512::new();
    inner.update(ipad.as_slice());
    inner.update(data);
    let mut inner_hash = inner.finalize();

    let mut outer = Sha512::new();
    outer.update(opad.as_slice());
    outer.update(inner_hash);
    let out: [u8; 64] = outer.finalize().into();
    inner_hash.zeroize();
    Zeroizing::new(out)
}

/// Pure-Rust PBKDF2-HMAC-SHA512 producing a 64-byte derived key (1 block) with full zeroization.
pub fn pbkdf2_hmac_sha512_64(password: &[u8], salt: &[u8], rounds: u32) -> Zeroizing<[u8; 64]> {
    let mut salt_block = Zeroizing::new(Vec::with_capacity(salt.len() + 4));
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());

    let mut u = hmac_sha512(password, &salt_block);
    let mut t = Zeroizing::new(*u);
    for _ in 1..rounds {
        u = hmac_sha512(password, &*u);
        for i in 0..64 {
            t[i] ^= u[i];
        }
    }
    t
}

/// Validates an optional BIP-39 25th-word passphrase (printable ASCII-only to prevent
/// cross-platform Unicode NFKD normalization mismatches or accidental control-char typos).
pub fn validate_bip39_passphrase(passphrase: &str) -> Result<(), String> {
    if !passphrase.is_ascii() {
        return Err(
            "BIP-39 optional passphrase must be ASCII-only to guarantee deterministic cross-platform recovery"
                .to_string(),
        );
    }
    if passphrase.bytes().any(|b| b.is_ascii_control()) {
        return Err(
            "BIP-39 optional passphrase must not contain ASCII control characters".to_string(),
        );
    }
    if passphrase.len() > 256 {
        return Err("BIP-39 optional passphrase exceeds 256 characters".to_string());
    }
    Ok(())
}

/// Canonicalizes a BIP-39 mnemonic (validating wordlist membership and SHA-256 checksum) and
/// derives its standard 64-byte BIP-39 seed via PBKDF2-HMAC-SHA512 (2048 rounds).
pub fn bip39_mnemonic_to_seed(
    mnemonic: &str,
    passphrase: &str,
) -> Result<(Zeroizing<Vec<u8>>, Zeroizing<[u8; 64]>), String> {
    validate_bip39_passphrase(passphrase)?;
    let entropy = Zeroizing::new(crate::pq_vault::bip39_to_entropy(mnemonic)?);
    let canonical_words = crate::pq_vault::entropy_to_bip39(&entropy)?;
    let normalized = Zeroizing::new(canonical_words.join(" "));

    let mut salt = Zeroizing::new(Vec::with_capacity(8 + passphrase.len()));
    salt.extend_from_slice(b"mnemonic");
    salt.extend_from_slice(passphrase.as_bytes());

    let seed = pbkdf2_hmac_sha512_64(normalized.as_bytes(), &salt, BIP39_PBKDF2_ROUNDS);
    Ok((entropy, seed))
}

/// BIP-32 extended private key used strictly inside HD derivation (never implements `Debug`).
#[derive(Clone)]
pub struct HdExtPrivKey {
    depth: u8,
    #[allow(dead_code)]
    parent_fingerprint: [u8; 4],
    #[allow(dead_code)]
    child_number: u32,
    chain_code: [u8; 32],
    secret: [u8; 32],
}

impl Drop for HdExtPrivKey {
    fn drop(&mut self) {
        self.chain_code.zeroize();
        self.secret.zeroize();
    }
}

impl HdExtPrivKey {
    pub fn from_seed(seed: &[u8]) -> Result<Self, String> {
        if seed.len() < 16 || seed.len() > 64 {
            return Err("BIP-32 master seed must be between 16 and 64 bytes".to_string());
        }
        let i = hmac_sha512(b"Bitcoin seed", seed);
        let mut secret = [0u8; 32];
        let mut chain_code = [0u8; 32];
        secret.copy_from_slice(&i[..32]);
        chain_code.copy_from_slice(&i[32..]);
        if SecretKey::from_slice(&secret).is_err() {
            secret.zeroize();
            chain_code.zeroize();
            return Err("invalid BIP-32 master secret key".to_string());
        }
        Ok(Self {
            depth: 0,
            parent_fingerprint: [0u8; 4],
            child_number: 0,
            chain_code,
            secret,
        })
    }

    pub fn secret_key(&self) -> Result<SecretKey, String> {
        SecretKey::from_slice(&self.secret).map_err(|_| "invalid BIP-32 secret key".to_string())
    }

    pub fn secret_bytes(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.secret)
    }

    pub fn compressed_pubkey(&self) -> Result<[u8; 33], String> {
        let sk = self.secret_key()?;
        Ok(PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &sk).serialize())
    }

    pub fn fingerprint(&self) -> Result<[u8; 4], String> {
        let pk = self.compressed_pubkey()?;
        let fp = hash160(&pk);
        Ok([fp[0], fp[1], fp[2], fp[3]])
    }

    pub fn derive_child(&self, index: u32) -> Result<Self, String> {
        let parent_sk = self.secret_key()?;
        let parent_pk =
            PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &parent_sk)
                .serialize();
        let fp = hash160(&parent_pk);

        let mut data = Zeroizing::new([0u8; 37]);
        if (index & HARDENED_BIT) != 0 {
            data[0] = 0x00;
            data[1..33].copy_from_slice(&self.secret);
        } else {
            data[0..33].copy_from_slice(&parent_pk);
        }
        data[33..37].copy_from_slice(&index.to_be_bytes());

        let i = hmac_sha512(&self.chain_code, &*data);
        let mut il = Zeroizing::new([0u8; 32]);
        let mut ir = [0u8; 32];
        il.copy_from_slice(&i[..32]);
        ir.copy_from_slice(&i[32..]);

        let tweak = Scalar::from_be_bytes(*il).map_err(|_| "invalid BIP-32 child scalar")?;
        let child_sk = parent_sk
            .add_tweak(&tweak)
            .map_err(|_| "invalid BIP-32 child key")?;
        let child_secret = child_sk.secret_bytes();

        Ok(Self {
            depth: self.depth.checked_add(1).ok_or("BIP-32 depth overflow")?,
            parent_fingerprint: [fp[0], fp[1], fp[2], fp[3]],
            child_number: index,
            chain_code: ir,
            secret: child_secret,
        })
    }

    /// Derives a child key starting at `start_index`, skipping any invalid BIP-32 child tweaks
    /// per the BIP-32 specification and returning `(child, actual_index)`.
    pub fn derive_child_skipping_invalid(&self, start_index: u32) -> Result<(Self, u32), String> {
        let hardened = (start_index & HARDENED_BIT) != 0;
        let base = start_index & !HARDENED_BIT;
        for offset in 0u32..32 {
            let Some(raw) = base.checked_add(offset) else {
                break;
            };
            if raw >= HARDENED_BIT {
                break;
            }
            let idx = if hardened { raw | HARDENED_BIT } else { raw };
            if let Ok(child) = self.derive_child(idx) {
                return Ok((child, raw));
            }
        }
        Err("failed to derive valid BIP-32 child key".to_string())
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
                .map_err(|_| format!("invalid BIP-32 path segment '{seg}'"))?;
            if idx >= HARDENED_BIT {
                return Err("BIP-32 index out of range".to_string());
            }
            let child_num = if hardened { idx | HARDENED_BIT } else { idx };
            cur = cur.derive_child(child_num)?;
        }
        Ok(cur)
    }

    #[cfg(test)]
    fn to_xprv_base58(&self) -> String {
        let mut raw = Zeroizing::new([0u8; 78]);
        raw[0..4].copy_from_slice(&[0x04, 0x88, 0xad, 0xe4]);
        raw[4] = self.depth;
        raw[5..9].copy_from_slice(&self.parent_fingerprint);
        raw[9..13].copy_from_slice(&self.child_number.to_be_bytes());
        raw[13..45].copy_from_slice(&self.chain_code);
        raw[45] = 0x00;
        raw[46..78].copy_from_slice(&self.secret);
        crate::ssp::base58check_encode(&*raw)
    }

    #[cfg(test)]
    fn to_xpub_base58(&self) -> Result<String, String> {
        let mut raw = [0u8; 78];
        raw[0..4].copy_from_slice(&[0x04, 0x88, 0xb2, 0x1e]);
        raw[4] = self.depth;
        raw[5..9].copy_from_slice(&self.parent_fingerprint);
        raw[9..13].copy_from_slice(&self.child_number.to_be_bytes());
        raw[13..45].copy_from_slice(&self.chain_code);
        raw[45..78].copy_from_slice(&self.compressed_pubkey()?);
        Ok(crate::ssp::base58check_encode(&raw))
    }
}

/// Non-secret HD wallet metadata persisted in the MAC-protected public header of `wallet.dat`.
/// Contains zero private keys, public keys, or chain codes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HdPublicMeta {
    pub scheme_id: u8,
    pub fingerprint: [u8; 4],
    pub birthday_height: i32,
    pub next_receive_index: u32,
    pub next_change_index: u32,
    pub has_passphrase: bool,
    pub seed_backed_up: bool,
}

impl HdPublicMeta {
    pub fn fingerprint_hex(&self) -> String {
        format!(
            "{:02x}{:02x}{:02x}{:02x}",
            self.fingerprint[0], self.fingerprint[1], self.fingerprint[2], self.fingerprint[3]
        )
    }
}

/// Master HD seed stored exclusively inside the encrypted secrets blob of `wallet.dat`.
/// Deliberately does NOT implement `Debug` and zeroizes all secret buffers on drop.
#[derive(Clone)]
pub struct HdMasterSeed {
    pub scheme_id: u8,
    pub entropy: Vec<u8>,
    pub seed: [u8; 64],
    pub fingerprint: [u8; 4],
    pub has_passphrase: bool,
}

impl Drop for HdMasterSeed {
    fn drop(&mut self) {
        self.entropy.zeroize();
        self.seed.zeroize();
    }
}

impl HdMasterSeed {
    /// Generates a brand-new 256-bit (24-word BIP-39) HD master seed from fail-closed OS CSPRNG.
    pub fn generate_new(passphrase: &str) -> Result<Self, String> {
        validate_bip39_passphrase(passphrase)?;
        for _ in 0..32 {
            let entropy = crate::crypto_rng::random_array::<32>()?;
            let words = crate::pq_vault::entropy_to_bip39_24(&entropy);
            let mnemonic = Zeroizing::new(words.join(" "));
            if let Ok(master) = Self::from_mnemonic(&mnemonic, passphrase) {
                return Ok(master);
            }
        }
        Err("failed to generate valid BIP-39 HD master seed from OS CSPRNG".to_string())
    }

    /// Reconstructs an HD master seed from a valid 12/15/18/21/24-word BIP-39 English phrase
    /// and optional ASCII 25th-word passphrase.
    pub fn from_mnemonic(mnemonic: &str, passphrase: &str) -> Result<Self, String> {
        let (entropy, seed) = bip39_mnemonic_to_seed(mnemonic, passphrase)?;
        Self::from_parts(
            HD_SCHEME_BIP39_V1,
            entropy.to_vec(),
            *seed,
            !passphrase.is_empty(),
        )
    }

    /// Reconstructs an `HdMasterSeed` from persisted secrets-blob fields and validates its
    /// BIP-32 master key and BIP-44 account chain, zeroizing inputs on any error path (L5).
    pub fn from_parts(
        scheme_id: u8,
        entropy: Vec<u8>,
        seed: [u8; 64],
        has_passphrase: bool,
    ) -> Result<Self, String> {
        let mut entropy = Zeroizing::new(entropy);
        let seed = Zeroizing::new(seed);
        if scheme_id != HD_SCHEME_BIP39_V1 {
            return Err(format!("unsupported HD seed scheme id {scheme_id}"));
        }
        if !matches!(entropy.len(), 16 | 20 | 24 | 28 | 32) {
            return Err("invalid HD seed entropy length".to_string());
        }
        let master = HdExtPrivKey::from_seed(&*seed)?;
        let fingerprint = master.fingerprint()?;
        // Verify the BIP-44 Flux account branch is derivable.
        let _ = master
            .derive_child(44 | HARDENED_BIT)?
            .derive_child(FLUX_SLIP44_COIN_TYPE | HARDENED_BIT)?
            .derive_child(HARDENED_BIT)?;
        Ok(Self {
            scheme_id,
            entropy: std::mem::take(&mut *entropy),
            seed: *seed,
            fingerprint,
            has_passphrase,
        })
    }

    /// Verifies that the stored entropy still encodes cleanly to a valid BIP-39 mnemonic and
    /// (when no 25th-word passphrase was used) re-derives the exact stored master seed and
    /// fingerprint before displaying recovery words to the operator.
    pub fn verify_entropy_consistency(&self) -> Result<(), String> {
        let mnemonic = self.mnemonic_words()?;
        let master = HdExtPrivKey::from_seed(&self.seed)?;
        if master.fingerprint()? != self.fingerprint {
            return Err("stored HD master seed does not match master fingerprint".to_string());
        }
        if !self.has_passphrase {
            let (_, derived_seed) = bip39_mnemonic_to_seed(&mnemonic, "")?;
            if *derived_seed != self.seed {
                return Err(
                    "stored HD entropy does not reproduce stored BIP-39 master seed".to_string(),
                );
            }
        }
        Ok(())
    }

    pub fn fingerprint_hex(&self) -> String {
        format!(
            "{:02x}{:02x}{:02x}{:02x}",
            self.fingerprint[0], self.fingerprint[1], self.fingerprint[2], self.fingerprint[3]
        )
    }

    /// Returns the canonical space-separated BIP-39 mnemonic inside a `Zeroizing<String>`.
    pub fn mnemonic_words(&self) -> Result<Zeroizing<String>, String> {
        let words = crate::pq_vault::entropy_to_bip39(&self.entropy)?;
        Ok(Zeroizing::new(words.join(" ")))
    }

    /// Derives the BIP-44 transparent Flux chain key `m/44'/19167'/0'/{0|1}/{index}` (compressed
    /// P2PKH), refusing hardened indices (`>= 0x8000_0000`) and skipping any invalid BIP-32 child
    /// tweaks, returning `(secret_bytes, used_index)`.
    pub fn derive_transparent_key(
        &self,
        change: bool,
        start_index: u32,
    ) -> Result<(Zeroizing<[u8; 32]>, u32), String> {
        if start_index >= HARDENED_BIT {
            return Err(
                "HD transparent derivation index must be non-hardened (< 0x80000000)".to_string(),
            );
        }
        let master = HdExtPrivKey::from_seed(&self.seed)?;
        let acct = master
            .derive_child(44 | HARDENED_BIT)?
            .derive_child(FLUX_SLIP44_COIN_TYPE | HARDENED_BIT)?
            .derive_child(HARDENED_BIT)?;
        let chain = acct.derive_child(u32::from(change))?;
        let (child, used_index) = chain.derive_child_skipping_invalid(start_index)?;
        Ok((child.secret_bytes(), used_index))
    }

    /// Derives a contiguous range `[start_index, start_index + count)` of compressed P2PKH
    /// `HASH160(pubkey)` entries along `m/44'/19167'/0'/{0|1}/i` deriving the account chain key
    /// once for fast UTXO-only gap-limit probing during seed recovery.
    pub fn derive_transparent_key_hashes(
        &self,
        change: bool,
        start_index: u32,
        count: u32,
    ) -> Result<Vec<(u32, [u8; 20])>, String> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let end_index = start_index
            .checked_add(count)
            .ok_or_else(|| "HD transparent derivation index overflow".to_string())?;
        if end_index > HARDENED_BIT {
            return Err(
                "HD transparent derivation index must be non-hardened (< 0x80000000)".to_string(),
            );
        }
        let master = HdExtPrivKey::from_seed(&self.seed)?;
        let acct = master
            .derive_child(44 | HARDENED_BIT)?
            .derive_child(FLUX_SLIP44_COIN_TYPE | HARDENED_BIT)?
            .derive_child(HARDENED_BIT)?;
        let chain = acct.derive_child(u32::from(change))?;
        let mut out = Vec::with_capacity(count as usize);
        for idx in start_index..end_index {
            let (child, used_index) = chain.derive_child_skipping_invalid(idx)?;
            let pubkey = child.compressed_pubkey()?;
            out.push((used_index, fluxd_primitives::hash::hash160(&pubkey)));
        }
        Ok(out)
    }

    /// Derives the standard Flux ZIP-32 Sapling extended spending key at `m/32'/19167'/{account}'`.
    pub fn derive_sapling_extsk(&self, account: u32) -> Result<Zeroizing<[u8; 169]>, String> {
        let master = ExtendedSpendingKey::master(&self.seed);
        let derived = ExtendedSpendingKey::from_path(
            &master,
            &[
                ChildIndex::hardened(32),
                ChildIndex::hardened(FLUX_SLIP44_COIN_TYPE),
                ChildIndex::hardened(account),
            ],
        );
        Ok(Zeroizing::new(derived.to_bytes()))
    }

    /// Derives a one-way domain-separated 32-byte Post Quantum Hash Vault master seed from the
    /// 64-byte BIP-39 seed. Never uses non-hardened derivation and never exposes an xpub.
    pub fn derive_pq_master_seed(&self) -> Zeroizing<[u8; 32]> {
        let full = hmac_sha512(b"fluxd-rust:hd-v1:pq-vault", &self.seed);
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(&full[..32]);
        out
    }

    /// Derives a one-way domain-separated 32-byte SSP 2-of-2 local co-signer seed from the
    /// 64-byte BIP-39 seed (M6). Storing this sub-seed in `ssp_vault.json` ensures compromise of
    /// `ssp_vault.json` can never derive transparent, Sapling, or PQ Vault keys, while the single
    /// wallet recovery phrase still deterministically reproduces the SSP co-signer half.
    pub fn derive_ssp_seed(&self) -> Zeroizing<[u8; 32]> {
        let full = hmac_sha512(b"fluxd-rust:hd-v1:ssp-vault", &self.seed);
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(&full[..32]);
        out
    }

    /// Derives a deterministic, domain-separated FluxNode identity private key (`fluxnodeprivkey`)
    /// bound to a specific collateral outpoint (`txid`, `vout`) from the unified 64-byte HD seed.
    /// Restoring the 24-word recovery phrase reproduces the exact same node identity keys without
    /// storing plaintext keys in an external `fluxnode.conf`.
    pub fn derive_fluxnode_identity_key(
        &self,
        txid: &fluxd_consensus::Hash256,
        vout: u32,
    ) -> Result<Zeroizing<[u8; 32]>, String> {
        let mut msg = Zeroizing::new([0u8; 64 + 32 + 4 + 4]);
        msg[..64].copy_from_slice(&self.seed);
        msg[64..96].copy_from_slice(txid);
        msg[96..100].copy_from_slice(&vout.to_le_bytes());
        for counter in 0u32..32 {
            msg[100..104].copy_from_slice(&counter.to_le_bytes());
            let digest = hmac_sha512(b"fluxd-rust:hd-v1:fluxnode-key", &*msg);
            let mut key = Zeroizing::new([0u8; 32]);
            key.copy_from_slice(&digest[..32]);
            if let Ok(mut sk) = SecretKey::from_slice(&*key) {
                sk.non_secure_erase();
                return Ok(key);
            }
        }
        Err("failed to derive valid FluxNode identity secret key".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::params::Network;
    use fluxd_primitives::address::script_pubkey_to_address;
    use fluxd_primitives::hash::sha256;

    fn hex_lower(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        crate::ssp::hex_decode(hex).expect("valid test hex")
    }

    #[test]
    fn bip39_english_wordlist_matches_canonical_sha256() {
        let digest = sha256(crate::pq_vault::bip39_english_raw().as_bytes());
        assert_eq!(
            hex_lower(&digest),
            "2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda"
        );
    }

    #[test]
    fn rfc4231_hmac_sha256_and_sha512_test_vectors() {
        // RFC 4231 Test Case 1
        let key1 = [0x0bu8; 20];
        let data1 = b"Hi There";
        assert_eq!(
            hex_lower(&hmac_sha256(&key1, data1)),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex_lower(&*hmac_sha512(&key1, data1)),
            "87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cdedaa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854"
        );

        // RFC 4231 Test Case 2 (Jefe)
        let key2 = b"Jefe";
        let data2 = b"what do ya want for nothing?";
        assert_eq!(
            hex_lower(&hmac_sha256(key2, data2)),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex_lower(&*hmac_sha512(key2, data2)),
            "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea2505549758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
        );

        // RFC 4231 Test Case 6 (key longer than block size: 131 bytes of 0xaa)
        let key6 = [0xaau8; 131];
        let data6 = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_eq!(
            hex_lower(&hmac_sha256(&key6, data6)),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        assert_eq!(
            hex_lower(&*hmac_sha512(&key6, data6)),
            "80b24263c7c1a3ebb71493c1dd7be8b49b46d1f41b4aeec1121b013783f8f3526b56d037e05f2598bd0fd2215d6a1e5295e64f73f63f0aec8b915a985d786598"
        );
    }

    #[test]
    fn bip39_official_trezor_passphrase_vectors() {
        // Official BIP-39 vector #1: 128-bit all zeros with passphrase "TREZOR"
        let (ent1, seed1) = bip39_mnemonic_to_seed(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            "TREZOR",
        )
        .expect("bip39 v1");
        assert_eq!(hex_lower(&ent1), "00000000000000000000000000000000");
        assert_eq!(
            hex_lower(&*seed1),
            "c55257c360c07c72029aebc1b53c05ed0362ada38ead3e3e9efa3708e53495531f09a6987599d18264c1e1c92f2cf141630c7a3c4ab7c81b2f001698e7463b04"
        );

        // Official BIP-39 vector: 256-bit all zeros with passphrase "TREZOR"
        let (ent2, seed2) = bip39_mnemonic_to_seed(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art",
            "TREZOR",
        )
        .expect("bip39 24w zeros");
        assert_eq!(hex_lower(&ent2), "00".repeat(32));
        assert_eq!(
            hex_lower(&*seed2),
            "bda85446c68413707090a52022edd26a1c9462295029f2e60cd7c4f2bbd3097170af7a4d73245cafa9c3cca8d561a7c3de6f5d4a10be8ed2a5e608d68f92fcc8"
        );

        // Official BIP-39 vector: 256-bit 7f7f... with passphrase "TREZOR"
        let (ent3, seed3) = bip39_mnemonic_to_seed(
            "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title",
            "TREZOR",
        )
        .expect("bip39 24w 7f");
        assert_eq!(hex_lower(&ent3), "7f".repeat(32));
        assert_eq!(
            hex_lower(&*seed3),
            "bc09fca1804f7e69da93c2f2028eb238c227f2e9dda30cd63699232578480a4021b146ad717fbb7e451ce9eb835f43620bf5c514db0f8add49f5d121449d3e87"
        );

        // 15-word valid phrase is accepted and non-ASCII passphrase is rejected.
        let (ent15, _) = bip39_mnemonic_to_seed(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon address",
            "",
        )
        .expect("15-word phrase");
        assert_eq!(ent15.len(), 20);
        assert!(bip39_mnemonic_to_seed(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            "café",
        )
        .is_err());

        // Mistyped word error must never echo the secret word.
        let err = bip39_mnemonic_to_seed(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon supersecretword",
            "",
        )
        .expect_err("invalid word");
        assert!(!err.contains("supersecretword"));
        assert!(err.contains("word #12"));
    }

    #[test]
    fn bip32_official_test_vectors_1_to_4() {
        // BIP-32 Vector 1
        let m1 = HdExtPrivKey::from_seed(&hex_bytes("000102030405060708090a0b0c0d0e0f"))
            .expect("v1 master");
        assert_eq!(
            m1.to_xprv_base58(),
            "xprv9s21ZrQH143K3QTDL4LXw2F7HEK3wJUD2nW2nRk4stbPy6cq3jPPqjiChkVvvNKmPGJxWUtg6LnF5kejMRNNU3TGtRBeJgk33yuGBxrMPHi"
        );
        assert_eq!(
            m1.to_xpub_base58().unwrap(),
            "xpub661MyMwAqRbcFtXgS5sYJABqqG9YLmC4Q1Rdap9gSE8NqtwybGhePY2gZ29ESFjqJoCu1Rupje8YtGqsefD265TMg7usUDFdp6W1EGMcet8"
        );
        let c1 = m1.derive_path("m/0'/1/2'/2/1000000000").expect("v1 path");
        assert_eq!(
            c1.to_xprv_base58(),
            "xprvA41z7zogVVwxVSgdKUHDy1SKmdb533PjDz7J6N6mV6uS3ze1ai8FHa8kmHScGpWmj4WggLyQjgPie1rFSruoUihUZREPSL39UNdE3BBDu76"
        );
        assert_eq!(
            c1.to_xpub_base58().unwrap(),
            "xpub6H1LXWLaKsWFhvm6RVpEL9P4KfRZSW7abD2ttkWP3SSQvnyA8FSVqNTEcYFgJS2UaFcxupHiYkro49S8yGasTvXEYBVPamhGW6cFJodrTHy"
        );

        // BIP-32 Vector 2
        let m2 = HdExtPrivKey::from_seed(&hex_bytes(
            "fffcf9f6f3f0edeae7e4e1dedbd8d5d2cfccc9c6c3c0bdbab7b4b1aeaba8a5a29f9c999693908d8a8784817e7b7875726f6c696663605d5a5754514e4b484542",
        ))
        .expect("v2 master");
        let c2 = m2
            .derive_path("m/0/2147483647'/1/2147483646'/2")
            .expect("v2 path");
        assert_eq!(
            c2.to_xprv_base58(),
            "xprvA2nrNbFZABcdryreWet9Ea4LvTJcGsqrMzxHx98MMrotbir7yrKCEXw7nadnHM8Dq38EGfSh6dqA9QWTyefMLEcBYJUuekgW4BYPJcr9E7j"
        );
        assert_eq!(
            c2.to_xpub_base58().unwrap(),
            "xpub6FnCn6nSzZAw5Tw7cgR9bi15UV96gLZhjDstkXXxvCLsUXBGXPdSnLFbdpq8p9HmGsApME5hQTZ3emM2rnY5agb9rXpVGyy3bdW6EEgAtqt"
        );

        // BIP-32 Vector 3 (leading zero retention)
        let m3 = HdExtPrivKey::from_seed(&hex_bytes(
            "4b381541583be4423346c643850da4b320e46a87ae3d2a4e6da11eba819cd4acba45d239319ac14f863b8d5ab5a0d0c64d2e8a1e7d1457df2e5a3c51c73235be",
        ))
        .expect("v3 master");
        let c3 = m3.derive_path("m/0'").expect("v3 path");
        assert_eq!(
            c3.to_xprv_base58(),
            "xprv9uPDJpEQgRQfDcW7BkF7eTya6RPxXeJCqCJGHuCJ4GiRVLzkTXBAJMu2qaMWPrS7AANYqdq6vcBcBUdJCVVFceUvJFjaPdGZ2y9WACViL4L"
        );

        // BIP-32 Vector 4 (leading zero retention on child)
        let m4 = HdExtPrivKey::from_seed(&hex_bytes(
            "3ddd5602285899a946114506157c7997e5444528f3003f6134712147db19b678",
        ))
        .expect("v4 master");
        let c4 = m4.derive_path("m/0'/1'").expect("v4 path");
        assert_eq!(
            c4.to_xprv_base58(),
            "xprv9xJocDuwtYCMNAo3Zw76WENQeAS6WGXQ55RCy7tDJ8oALr4FWkuVoHJeHVAcAqiZLE7Je3vZJHxspZdFHfnBEjHqU5hG1Jaj32dVoS6XLT1"
        );
    }

    #[test]
    fn unified_hd_seed_derives_deterministic_flux_bip44_sapling_pq_and_ssp() {
        let mnemonic = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art";
        let hd = HdMasterSeed::from_mnemonic(mnemonic, "").expect("hd seed");
        let hd_pass = HdMasterSeed::from_mnemonic(mnemonic, "extra-25th-word").expect("hd pass");
        assert_ne!(
            hd.fingerprint, hd_pass.fingerprint,
            "25th word must derive an independent wallet tree and fingerprint"
        );
        assert_eq!(hd.mnemonic_words().unwrap().as_str(), mnemonic);

        // Deterministic Flux BIP-44 receive address m/44'/19167'/0'/0/0
        let (sk0, idx0) = hd.derive_transparent_key(false, 0).expect("recv 0");
        assert_eq!(idx0, 0);
        let sk0_key = SecretKey::from_slice(&*sk0).expect("valid sk");
        let pk0 =
            PublicKey::from_secret_key(crate::crypto_rng::randomized_secp(), &sk0_key).serialize();
        let kh0 = hash160(&pk0);
        let mut spk0 = Vec::with_capacity(25);
        spk0.extend_from_slice(&[0x76, 0xa9, 0x14]);
        spk0.extend_from_slice(&kh0);
        spk0.extend_from_slice(&[0x88, 0xac]);
        let addr0 = script_pubkey_to_address(&spk0, Network::Mainnet).expect("mainnet addr");
        assert_eq!(
            addr0, "t1bGe398K9Yk6BneuQ6hg4wBP6tLrTqEYkN",
            "Flux BIP-44 m/44'/19167'/0'/0/0 must match cross-wallet vector"
        );

        // Re-deriving yields bit-for-bit identical Flux address and Sapling key.
        let hd_again = HdMasterSeed::from_mnemonic(mnemonic, "").expect("hd again");
        let (sk0_b, _) = hd_again.derive_transparent_key(false, 0).expect("recv 0 b");
        assert_eq!(*sk0, *sk0_b);
        let (chg0, _) = hd.derive_transparent_key(true, 0).expect("change 0");
        assert_ne!(*sk0, *chg0);

        let sap0 = hd.derive_sapling_extsk(0).expect("sapling 0");
        let sap0_b = hd_again.derive_sapling_extsk(0).expect("sapling 0 b");
        assert_eq!(*sap0, *sap0_b);
        let sap1 = hd.derive_sapling_extsk(1).expect("sapling 1");
        assert_ne!(*sap0, *sap1);

        // Domain-separated PQ master seed is distinct from raw BIP-39 seed & BIP-44 keys.
        let pq_seed = hd.derive_pq_master_seed();
        assert_ne!(&pq_seed[..], &hd.seed[..32]);
        assert_ne!(&pq_seed[..], &sk0[..]);
        let (pq_spec, _) = crate::pq_vault::derive_pq_single_vault(&*pq_seed, 0, Network::Mainnet)
            .expect("pq single");
        assert!(pq_spec.address.starts_with("t3"));

        // M6: SSP BIP-48 co-signer derives from a one-way domain-separated 32-byte sub-seed,
        // distinct from both the raw BIP-39 master seed and the PQ vault sub-seed.
        let ssp_seed = hd.derive_ssp_seed();
        assert_ne!(&ssp_seed[..], &hd.seed[..32]);
        assert_ne!(&ssp_seed[..], &pq_seed[..]);
        let ssp = crate::ssp::SspVaultState::from_seed(&*ssp_seed, None).expect("ssp from hd");
        assert!(ssp.wallet_btc_xpub.starts_with("xpub"));
        assert!(ssp.wallet_flux_xpub.starts_with("xpub"));

        // M3 / L4 / Info guards:
        assert!(hd.derive_transparent_key(false, 0x8000_0000).is_err());
        assert!(validate_bip39_passphrase("line\nbreak").is_err());
        assert!(hd.verify_entropy_consistency().is_ok());
    }
}
