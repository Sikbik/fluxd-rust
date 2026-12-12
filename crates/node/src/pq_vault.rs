//! Post Quantum Hash Vaults (standard P2SH) compatible with live Flux mainnet
//! and C++ `fluxd` v9.1.0 without requiring a soft fork or hard fork.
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
//! ## Security Properties (No Soft Fork or Hard Fork Required)
//! - **Quantum resistance at rest**: Only `HASH160(redeemScript)` is exposed on-chain before
//!   spending; neither the secp256k1 public key nor the 256-bit SHA-256 preimage is public.
//! - **100% C++ `fluxd` v9.1.0 standardness**: 70-byte redeem script (`<= 520` B), 1 sigop
//!   (`<= 15`), ~177-byte push-only `scriptSig` (`<= 1,650` B), low-S strict DER signature.
//! - **Single-use discipline**: Once spent, both the preimage and public key become public;
//!   vaults MUST NEVER be reused after spending.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_primitives::address::script_pubkey_to_address;
use fluxd_primitives::hash::{hash160, sha256};
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{verify_script, STANDARD_SCRIPT_VERIFY_FLAGS};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
#[cfg(test)]
use secp256k1::Secp256k1;
use secp256k1::{Message, PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const PQ_VAULT_PREIMAGE_LEN: usize = 32;
pub const PQ_VAULT_REDEEM_SCRIPT_LEN: usize = 70;
pub const PQ_MULTISIG_REDEEM_SCRIPT_LEN: usize = 141;
pub const PQ_VAULT_FILE_NAME: &str = "pq_vault.json";
const PQ_VAULT_SEAL_AAD: &[u8] = b"fluxd-pq-vault-v1";
const BIP39_ENGLISH_RAW: &str = include_str!("bip39_english.txt");

const OP_0: u8 = 0x00;
const OP_2: u8 = 0x52;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_SHA256: u8 = 0xa8;
const OP_HASH160: u8 = 0xa9;
const OP_EQUAL: u8 = 0x87;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKMULTISIG: u8 = 0xae;
const OP_PUSHDATA1: u8 = 0x4c;

/// A newly generated single-use Post Quantum Hash Vault (standard P2SH).
pub struct PqVaultSpec {
    pub address: String,
    pub script_pubkey: Vec<u8>,
    pub redeem_script: Vec<u8>,
    pub commit_hash: Hash256,
    pub pubkey: [u8; 33],
    pub preimage: [u8; PQ_VAULT_PREIMAGE_LEN],
}

impl Drop for PqVaultSpec {
    fn drop(&mut self) {
        self.preimage.zeroize();
    }
}

/// Builds the canonical 70-byte Post Quantum Hash Vault redeem script:
/// `OP_SHA256 <32-byte commit_hash> OP_EQUALVERIFY <33-byte pubkey> OP_CHECKSIG`.
pub fn build_pq_vault_redeem_script(commit_hash: &Hash256, pubkey: &[u8; 33]) -> Vec<u8> {
    let mut script = Vec::with_capacity(PQ_VAULT_REDEEM_SCRIPT_LEN);
    script.push(OP_SHA256);
    script.push(0x20);
    script.extend_from_slice(commit_hash);
    script.push(OP_EQUALVERIFY);
    script.push(0x21);
    script.extend_from_slice(pubkey);
    script.push(OP_CHECKSIG);
    debug_assert_eq!(script.len(), PQ_VAULT_REDEEM_SCRIPT_LEN);
    script
}

/// Parses a canonical 70-byte Post Quantum Hash Vault redeem script back into `(commit_hash, pubkey)`.
pub fn parse_pq_vault_redeem_script(script: &[u8]) -> Option<(Hash256, [u8; 33])> {
    if script.len() != PQ_VAULT_REDEEM_SCRIPT_LEN {
        return None;
    }
    if script[0] != OP_SHA256
        || script[1] != 0x20
        || script[34] != OP_EQUALVERIFY
        || script[35] != 0x21
        || script[69] != OP_CHECKSIG
    {
        return None;
    }
    if script[36] != 0x02 && script[36] != 0x03 {
        return None;
    }
    let mut commit_hash = [0u8; 32];
    commit_hash.copy_from_slice(&script[2..34]);
    let mut pubkey = [0u8; 33];
    pubkey.copy_from_slice(&script[36..69]);
    Some((commit_hash, pubkey))
}

/// Returns the standard 23-byte P2SH `scriptPubKey` (`OP_HASH160 <20B> OP_EQUAL`) for `redeem_script`.
pub fn pq_vault_script_pubkey(redeem_script: &[u8]) -> Vec<u8> {
    let h = hash160(redeem_script);
    let mut out = Vec::with_capacity(23);
    out.push(OP_HASH160);
    out.push(0x14);
    out.extend_from_slice(&h);
    out.push(OP_EQUAL);
    out
}

/// Encodes the P2SH address (`t3...` on mainnet) for a PQ vault redeem script.
pub fn pq_vault_address(redeem_script: &[u8], network: Network) -> Result<String, String> {
    let spk = pq_vault_script_pubkey(redeem_script);
    script_pubkey_to_address(&spk, network)
        .ok_or_else(|| "failed to encode PQ vault P2SH address".to_string())
}

/// Pure-Rust HMAC-SHA256 for quantum-resistant deterministic preimage and key derivation.
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK_SIZE: usize = 64;
    let mut k_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    k_block.zeroize();
    ipad.zeroize();
    opad.zeroize();
    out.into()
}

fn derive_pq_domain_bytes(master_seed: &[u8], domain: &[u8], index: u32, tweak: u8) -> [u8; 32] {
    let mut msg = Vec::with_capacity(domain.len() + 5);
    msg.extend_from_slice(domain);
    msg.extend_from_slice(&index.to_be_bytes());
    if tweak != 0 {
        msg.push(tweak);
    }
    let out = hmac_sha256(master_seed, &msg);
    msg.zeroize();
    out
}

fn derive_pq_seckey(master_seed: &[u8], domain: &[u8], index: u32) -> Result<SecretKey, String> {
    for tweak in 0u8..=u8::MAX {
        let mut raw = derive_pq_domain_bytes(master_seed, domain, index, tweak);
        let res = SecretKey::from_slice(&raw);
        raw.zeroize();
        if let Ok(sk) = res {
            return Ok(sk);
        }
    }
    Err("failed to derive valid secp256k1 secret key from master seed".to_string())
}

/// Deterministically derives a 1-of-1 Post Quantum Hash Vault (both 256-bit SHA-256 preimage and
/// secp256k1 signing key) from `master_seed` at `index` using domain-separated HMAC-SHA256.
pub fn derive_pq_single_vault(
    master_seed: &[u8],
    index: u32,
    network: Network,
) -> Result<(PqVaultSpec, SecretKey), String> {
    if master_seed.len() < 16 {
        return Err("master seed must be at least 16 bytes".to_string());
    }
    let preimage = derive_pq_domain_bytes(
        master_seed,
        b"fluxd-rust:pq-vault-v1:1of1:preimage:",
        index,
        0,
    );
    let sk = derive_pq_seckey(master_seed, b"fluxd-rust:pq-vault-v1:1of1:seckey:", index)?;
    let secp = crate::crypto_rng::randomized_secp();
    let pk = PublicKey::from_secret_key(secp, &sk).serialize();
    let spec = generate_pq_vault_with_preimage(&pk, preimage, network)?;
    Ok((spec, sk))
}

/// Deterministically derives a 2-of-2 Quantum Multisig vault (both independent 256-bit
/// SHA-256 preimages and both secp256k1 signing keys, sorted to match `pubkeys_sorted`)
/// from `master_seed` at `index` using domain-separated HMAC-SHA256.
pub fn derive_pq_multisig_vault(
    master_seed: &[u8],
    index: u32,
    network: Network,
) -> Result<(PqMultisigVaultSpec, [SecretKey; 2]), String> {
    if master_seed.len() < 16 {
        return Err("master seed must be at least 16 bytes".to_string());
    }
    let pre_a = derive_pq_domain_bytes(
        master_seed,
        b"fluxd-rust:pq-vault-v1:2of2:preimage:0:",
        index,
        0,
    );
    let pre_b = derive_pq_domain_bytes(
        master_seed,
        b"fluxd-rust:pq-vault-v1:2of2:preimage:1:",
        index,
        0,
    );
    let sk_a = derive_pq_seckey(master_seed, b"fluxd-rust:pq-vault-v1:2of2:seckey:0:", index)?;
    let sk_b = derive_pq_seckey(master_seed, b"fluxd-rust:pq-vault-v1:2of2:seckey:1:", index)?;
    let secp = crate::crypto_rng::randomized_secp();
    let pk_a = PublicKey::from_secret_key(secp, &sk_a).serialize();
    let pk_b = PublicKey::from_secret_key(secp, &sk_b).serialize();
    let spec = generate_pq_multisig_vault_with_preimages(&pk_a, pre_a, &pk_b, pre_b, network)?;
    let sorted_sks = if pk_a < pk_b {
        [sk_a, sk_b]
    } else {
        [sk_b, sk_a]
    };
    Ok((spec, sorted_sks))
}

/// Generates a fresh single-use Post Quantum Hash Vault bound to `pubkey` with a CSPRNG 256-bit preimage.
pub fn generate_pq_vault(pubkey: &[u8; 33], network: Network) -> Result<PqVaultSpec, String> {
    let preimage = crate::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()?;
    generate_pq_vault_with_preimage(pubkey, *preimage, network)
}

/// Deterministic constructor from an explicit 32-byte preimage (also used by tests).
pub fn generate_pq_vault_with_preimage(
    pubkey: &[u8; 33],
    preimage: [u8; PQ_VAULT_PREIMAGE_LEN],
    network: Network,
) -> Result<PqVaultSpec, String> {
    PublicKey::from_slice(pubkey).map_err(|_| "invalid compressed secp256k1 pubkey".to_string())?;
    let commit_hash = sha256(&preimage);
    let redeem_script = build_pq_vault_redeem_script(&commit_hash, pubkey);
    let script_pubkey = pq_vault_script_pubkey(&redeem_script);
    let address = script_pubkey_to_address(&script_pubkey, network)
        .ok_or_else(|| "failed to encode PQ vault P2SH address".to_string())?;
    Ok(PqVaultSpec {
        address,
        script_pubkey,
        redeem_script,
        commit_hash,
        pubkey: *pubkey,
        preimage,
    })
}

fn push_minimal_data(out: &mut Vec<u8>, data: &[u8]) -> Result<(), String> {
    if data.len() < 76 {
        out.push(data.len() as u8);
    } else if data.len() <= 255 {
        out.push(OP_PUSHDATA1);
        out.push(data.len() as u8);
    } else {
        return Err("script push element exceeds 255 bytes".to_string());
    }
    out.extend_from_slice(data);
    Ok(())
}

/// Signs input `input_index` of `tx` spending a Post Quantum Hash Vault UTXO and self-verifies
/// the resulting `scriptSig` against `STANDARD_SCRIPT_VERIFY_FLAGS`.
pub fn sign_pq_vault_input(
    tx: &mut Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    secret_key: &SecretKey,
    preimage: &[u8; PQ_VAULT_PREIMAGE_LEN],
    redeem_script: &[u8],
) -> Result<(), String> {
    if input_index >= tx.vin.len() {
        return Err("input index out of range".to_string());
    }
    let (expected_commit, expected_pubkey) = parse_pq_vault_redeem_script(redeem_script)
        .ok_or_else(|| "redeem script is not a canonical Post Quantum Hash Vault".to_string())?;

    let actual_commit = sha256(preimage);
    if actual_commit != expected_commit {
        return Err("PQ vault preimage does not match commit hash in redeem script".to_string());
    }

    let secp = crate::crypto_rng::randomized_secp();
    let derived_pubkey = PublicKey::from_secret_key(secp, secret_key).serialize();
    if derived_pubkey != expected_pubkey {
        return Err("signing key does not match pubkey in PQ vault redeem script".to_string());
    }

    let sighash = signature_hash(
        tx,
        Some(input_index),
        redeem_script,
        amount,
        SighashType(SIGHASH_ALL),
        consensus_branch_id,
    )
    .map_err(|err| format!("failed to compute PQ vault sighash: {err}"))?;

    let msg = Message::from_digest(sighash);
    let mut sig = crate::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
    sig.normalize_s();
    let mut sig_bytes = sig.serialize_der().to_vec();
    sig_bytes.push(SIGHASH_ALL as u8);

    let mut script_sig =
        Vec::with_capacity(sig_bytes.len() + PQ_VAULT_PREIMAGE_LEN + redeem_script.len() + 6);
    push_minimal_data(&mut script_sig, &sig_bytes)?;
    push_minimal_data(&mut script_sig, preimage)?;
    push_minimal_data(&mut script_sig, redeem_script)?;
    tx.vin[input_index].script_sig = script_sig;

    let script_pubkey = pq_vault_script_pubkey(redeem_script);
    verify_script(
        &tx.vin[input_index].script_sig,
        &script_pubkey,
        tx,
        input_index,
        amount,
        STANDARD_SCRIPT_VERIFY_FLAGS,
        consensus_branch_id,
    )
    .map_err(|err| format!("PQ vault self-verification failed: {err:?}"))?;

    Ok(())
}

/// 2-of-2 Post Quantum Hash Vault multisig specification.
///
/// ## Redeem Script (141 bytes — 100% standard on live Flux mainnet & C++ `fluxd` v9.1.0)
/// ```text
/// OP_SHA256 <32B commit_1> OP_EQUALVERIFY
/// OP_SHA256 <32B commit_2> OP_EQUALVERIFY
/// OP_2 <33B sorted_pk1> <33B sorted_pk2> OP_2 OP_CHECKMULTISIG
/// ```
///
/// Moving funds requires BOTH independent secp256k1 signatures AND BOTH independent
/// 256-bit SHA-256 secret preimages (one per cosigner). Even a quantum adversary who
/// compromises ECDSA AND one cosigner device cannot spend without both hash preimages.
pub struct PqMultisigVaultSpec {
    pub address: String,
    pub script_pubkey: Vec<u8>,
    pub redeem_script: Vec<u8>,
    pub pubkeys_sorted: [[u8; 33]; 2],
    pub commits_sorted: [Hash256; 2],
    pub preimages_sorted: [[u8; PQ_VAULT_PREIMAGE_LEN]; 2],
}

impl Drop for PqMultisigVaultSpec {
    fn drop(&mut self) {
        self.preimages_sorted[0].zeroize();
        self.preimages_sorted[1].zeroize();
    }
}

/// Parsed fields of a canonical 141-byte 2-of-2 PQ multisig redeem script.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ParsedPqMultisig {
    pub commits: [Hash256; 2],
    pub pubkeys: [[u8; 33]; 2],
}

/// Builds the canonical 141-byte 2-of-2 Quantum Multisig redeem script.
/// Keys and their paired commitments are sorted lexicographically by compressed pubkey.
pub fn build_pq_multisig_redeem_script(
    pk_a: &[u8; 33],
    commit_a: &Hash256,
    pk_b: &[u8; 33],
    commit_b: &Hash256,
) -> Result<Vec<u8>, String> {
    if pk_a == pk_b {
        return Err("2-of-2 PQ multisig requires two distinct public keys".to_string());
    }
    PublicKey::from_slice(pk_a).map_err(|_| "invalid compressed secp256k1 pubkey A".to_string())?;
    PublicKey::from_slice(pk_b).map_err(|_| "invalid compressed secp256k1 pubkey B".to_string())?;

    let ((pk1, c1), (pk2, c2)) = if pk_a < pk_b {
        ((pk_a, commit_a), (pk_b, commit_b))
    } else {
        ((pk_b, commit_b), (pk_a, commit_a))
    };

    let mut script = Vec::with_capacity(PQ_MULTISIG_REDEEM_SCRIPT_LEN);
    script.push(OP_SHA256);
    script.push(0x20);
    script.extend_from_slice(c1);
    script.push(OP_EQUALVERIFY);
    script.push(OP_SHA256);
    script.push(0x20);
    script.extend_from_slice(c2);
    script.push(OP_EQUALVERIFY);
    script.push(OP_2);
    script.push(0x21);
    script.extend_from_slice(pk1);
    script.push(0x21);
    script.extend_from_slice(pk2);
    script.push(OP_2);
    script.push(OP_CHECKMULTISIG);
    debug_assert_eq!(script.len(), PQ_MULTISIG_REDEEM_SCRIPT_LEN);
    Ok(script)
}

/// Parses a canonical 141-byte 2-of-2 PQ multisig redeem script.
pub fn parse_pq_multisig_redeem_script(script: &[u8]) -> Option<ParsedPqMultisig> {
    if script.len() != PQ_MULTISIG_REDEEM_SCRIPT_LEN {
        return None;
    }
    if script[0] != OP_SHA256
        || script[1] != 0x20
        || script[34] != OP_EQUALVERIFY
        || script[35] != OP_SHA256
        || script[36] != 0x20
        || script[69] != OP_EQUALVERIFY
        || script[70] != OP_2
        || script[71] != 0x21
        || script[105] != 0x21
        || script[139] != OP_2
        || script[140] != OP_CHECKMULTISIG
    {
        return None;
    }
    if (script[72] != 0x02 && script[72] != 0x03) || (script[106] != 0x02 && script[106] != 0x03) {
        return None;
    }
    let mut c1 = [0u8; 32];
    let mut c2 = [0u8; 32];
    let mut pk1 = [0u8; 33];
    let mut pk2 = [0u8; 33];
    c1.copy_from_slice(&script[2..34]);
    c2.copy_from_slice(&script[37..69]);
    pk1.copy_from_slice(&script[72..105]);
    pk2.copy_from_slice(&script[106..139]);
    Some(ParsedPqMultisig {
        commits: [c1, c2],
        pubkeys: [pk1, pk2],
    })
}

/// Generates a fresh 2-of-2 Quantum-Resistant Multisig Vault with two CSPRNG 256-bit preimages.
pub fn generate_pq_multisig_vault(
    pk_a: &[u8; 33],
    pk_b: &[u8; 33],
    network: Network,
) -> Result<PqMultisigVaultSpec, String> {
    let preimage_a = crate::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()?;
    let preimage_b = crate::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()?;
    generate_pq_multisig_vault_with_preimages(pk_a, *preimage_a, pk_b, *preimage_b, network)
}

/// Deterministic constructor from explicit 32-byte preimages (supports collaborative setup & tests).
pub fn generate_pq_multisig_vault_with_preimages(
    pk_a: &[u8; 33],
    preimage_a: [u8; PQ_VAULT_PREIMAGE_LEN],
    pk_b: &[u8; 33],
    preimage_b: [u8; PQ_VAULT_PREIMAGE_LEN],
    network: Network,
) -> Result<PqMultisigVaultSpec, String> {
    let commit_a = sha256(&preimage_a);
    let commit_b = sha256(&preimage_b);
    let redeem_script = build_pq_multisig_redeem_script(pk_a, &commit_a, pk_b, &commit_b)?;
    let script_pubkey = pq_vault_script_pubkey(&redeem_script);
    let address = script_pubkey_to_address(&script_pubkey, network)
        .ok_or_else(|| "failed to encode 2-of-2 PQ multisig P2SH address".to_string())?;

    let (pubkeys_sorted, commits_sorted, preimages_sorted) = if pk_a < pk_b {
        (
            [*pk_a, *pk_b],
            [commit_a, commit_b],
            [preimage_a, preimage_b],
        )
    } else {
        (
            [*pk_b, *pk_a],
            [commit_b, commit_a],
            [preimage_b, preimage_a],
        )
    };

    Ok(PqMultisigVaultSpec {
        address,
        script_pubkey,
        redeem_script,
        pubkeys_sorted,
        commits_sorted,
        preimages_sorted,
    })
}

/// Produces one cosigner's low-S DER ECDSA signature (`DER || SIGHASH_ALL`) for a 2-of-2 PQ multisig input.
pub fn sign_pq_multisig_partial(
    tx: &Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    secret_key: &SecretKey,
    redeem_script: &[u8],
) -> Result<([u8; 33], Vec<u8>), String> {
    if input_index >= tx.vin.len() {
        return Err("input index out of range".to_string());
    }
    let parsed = parse_pq_multisig_redeem_script(redeem_script)
        .ok_or_else(|| "redeem script is not a canonical 2-of-2 PQ multisig vault".to_string())?;
    let secp = crate::crypto_rng::randomized_secp();
    let signer_pk = PublicKey::from_secret_key(secp, secret_key).serialize();
    if signer_pk != parsed.pubkeys[0] && signer_pk != parsed.pubkeys[1] {
        return Err("signing key is not one of the two keys in this 2-of-2 PQ vault".to_string());
    }

    let sighash = signature_hash(
        tx,
        Some(input_index),
        redeem_script,
        amount,
        SighashType(SIGHASH_ALL),
        consensus_branch_id,
    )
    .map_err(|err| format!("failed to compute 2-of-2 PQ multisig sighash: {err}"))?;

    let msg = Message::from_digest(sighash);
    let mut sig = crate::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
    sig.normalize_s();
    let mut sig_bytes = sig.serialize_der().to_vec();
    sig_bytes.push(SIGHASH_ALL as u8);
    Ok((signer_pk, sig_bytes))
}

/// Assembles the final push-only `scriptSig` for a 2-of-2 Quantum Multisig Vault input from
/// both cosigners' signatures and both 32-byte preimages (in any order), and self-verifies
/// under `STANDARD_SCRIPT_VERIFY_FLAGS`.
#[allow(clippy::too_many_arguments)]
pub fn assemble_pq_multisig_input(
    tx: &mut Transaction,
    input_index: usize,
    amount: i64,
    consensus_branch_id: u32,
    sig_a: (&[u8; 33], &[u8]),
    sig_b: (&[u8; 33], &[u8]),
    preimage_a: &[u8; PQ_VAULT_PREIMAGE_LEN],
    preimage_b: &[u8; PQ_VAULT_PREIMAGE_LEN],
    redeem_script: &[u8],
) -> Result<(), String> {
    if input_index >= tx.vin.len() {
        return Err("input index out of range".to_string());
    }
    let parsed = parse_pq_multisig_redeem_script(redeem_script)
        .ok_or_else(|| "redeem script is not a canonical 2-of-2 PQ multisig vault".to_string())?;

    // Order signatures to match [sorted_pk1, sorted_pk2].
    let (ordered_sig1, ordered_sig2) = if *sig_a.0 == parsed.pubkeys[0]
        && *sig_b.0 == parsed.pubkeys[1]
    {
        (sig_a.1, sig_b.1)
    } else if *sig_b.0 == parsed.pubkeys[0] && *sig_a.0 == parsed.pubkeys[1] {
        (sig_b.1, sig_a.1)
    } else {
        return Err("signatures do not cover both public keys in this 2-of-2 PQ vault".to_string());
    };

    // Match both preimages against [commit_1, commit_2] in either order.
    let ha = sha256(preimage_a);
    let hb = sha256(preimage_b);
    let (ordered_p1, ordered_p2) = if ha == parsed.commits[0] && hb == parsed.commits[1] {
        (preimage_a, preimage_b)
    } else if hb == parsed.commits[0] && ha == parsed.commits[1] {
        (preimage_b, preimage_a)
    } else {
        return Err(
            "preimages do not match both SHA-256 commitments in this 2-of-2 PQ vault".to_string(),
        );
    };

    // Stack execution order (bottom -> top):
    //   OP_0 <sig1> <sig2> <preimage_2> <preimage_1> <redeem_script>
    let mut script_sig = Vec::with_capacity(
        1 + ordered_sig1.len()
            + ordered_sig2.len()
            + 2 * PQ_VAULT_PREIMAGE_LEN
            + redeem_script.len()
            + 12,
    );
    script_sig.push(OP_0);
    push_minimal_data(&mut script_sig, ordered_sig1)?;
    push_minimal_data(&mut script_sig, ordered_sig2)?;
    push_minimal_data(&mut script_sig, ordered_p2)?;
    push_minimal_data(&mut script_sig, ordered_p1)?;
    push_minimal_data(&mut script_sig, redeem_script)?;
    tx.vin[input_index].script_sig = script_sig;

    let script_pubkey = pq_vault_script_pubkey(redeem_script);
    verify_script(
        &tx.vin[input_index].script_sig,
        &script_pubkey,
        tx,
        input_index,
        amount,
        STANDARD_SCRIPT_VERIFY_FLAGS,
        consensus_branch_id,
    )
    .map_err(|err| format!("2-of-2 PQ multisig self-verification failed: {err:?}"))?;

    Ok(())
}

// ---------------------------------------------------------------------------
// BIP-39 English 24-Word / 12-Word Entropy Codec (Official 2048-Word List)
// ---------------------------------------------------------------------------

fn bip39_wordlist() -> &'static [&'static str] {
    static WORDS: OnceLock<Vec<&'static str>> = OnceLock::new();
    WORDS.get_or_init(|| {
        let words: Vec<&'static str> = BIP39_ENGLISH_RAW
            .lines()
            .map(str::trim)
            .filter(|w| !w.is_empty())
            .collect();
        debug_assert_eq!(words.len(), 2048);
        words
    })
}

pub fn bip39_english_raw() -> &'static str {
    BIP39_ENGLISH_RAW
}

/// Returns `true` if `word` (trimmed, ASCII lowercase) is in the canonical 2,048-word BIP-39
/// English wordlist.
pub fn is_valid_bip39_word(word: &str) -> bool {
    let lowered = word.trim().to_ascii_lowercase();
    if lowered.is_empty() || !lowered.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    bip39_wordlist().binary_search(&lowered.as_str()).is_ok()
}

/// Returns up to `max` canonical BIP-39 English words starting with `prefix` (case-insensitive).
pub fn bip39_word_suggestions(prefix: &str, max: usize) -> Vec<&'static str> {
    if max == 0 {
        return Vec::new();
    }
    let lowered = prefix.trim().to_ascii_lowercase();
    if lowered.is_empty() || !lowered.bytes().all(|b| b.is_ascii_lowercase()) {
        return Vec::new();
    }
    let wordlist = bip39_wordlist();
    let start = wordlist.partition_point(|&w| w < lowered.as_str());
    let mut out = Vec::with_capacity(max.min(8));
    for &word in &wordlist[start..] {
        if word.starts_with(lowered.as_str()) {
            out.push(word);
            if out.len() >= max {
                break;
            }
        } else {
            break;
        }
    }
    out
}

/// Encodes 16/20/24/28/32-byte (128..=256-bit) entropy into its canonical 12..=24-word BIP-39 English mnemonic.
pub fn entropy_to_bip39(entropy: &[u8]) -> Result<Vec<&'static str>, String> {
    let (word_count, checksum_bits) = match entropy.len() {
        16 => (12usize, 4usize),
        20 => (15usize, 5usize),
        24 => (18usize, 6usize),
        28 => (21usize, 7usize),
        32 => (24usize, 8usize),
        other => {
            return Err(format!(
                "unsupported BIP-39 entropy length {other} (expected 16, 20, 24, 28, or 32 bytes)"
            ));
        }
    };
    let wordlist = bip39_wordlist();
    let checksum = sha256(entropy)[0] & (0xffu8 << (8 - checksum_bits));
    let mut bits = zeroize::Zeroizing::new(vec![0u8; entropy.len() + 1]);
    bits[..entropy.len()].copy_from_slice(entropy);
    bits[entropy.len()] = checksum;

    let mut words = Vec::with_capacity(word_count);
    for word_idx in 0..word_count {
        let bit_offset = word_idx * 11;
        let mut index: usize = 0;
        for b in 0..11usize {
            let pos = bit_offset + b;
            let bit = (bits[pos / 8] >> (7 - (pos % 8))) & 1;
            index = (index << 1) | (bit as usize);
        }
        words.push(wordlist[index]);
    }
    Ok(words)
}

/// Encodes 256-bit (32-byte) entropy into its canonical 24-word BIP-39 English mnemonic.
pub fn entropy_to_bip39_24(entropy: &[u8; 32]) -> Vec<&'static str> {
    entropy_to_bip39(entropy).expect("32-byte BIP-39 entropy is always valid")
}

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
    rotated_hd_seed: Option<(Option<&str>, &[u8; 32], &str)>,
) -> Result<Option<crate::wallet::StagedPrivateFile>, String> {
    let Some(mut store) = PqVaultStore::load(data_dir)? else {
        return Ok(None);
    };
    if let Some((old_fp, new_pq_seed, new_fp)) = rotated_hd_seed {
        if store.vaults.is_empty() && store.hd_fingerprint_hex.as_deref() == old_fp {
            store.master_seed_hex.zeroize();
            store.master_seed_hex = crate::ssp::hex_encode(new_pq_seed);
            store.hd_fingerprint_hex = Some(new_fp.to_string());
            store.next_single_index = 0;
            store.next_multisig_index = 0;
        }
    }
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
                    "SECURITY ALERT: skipping unreadable PQ vault backup {} during key rotation: {err}",
                    path.display()
                );
                continue;
            }
        };
        if require_sealed && (store.has_unsealed_secrets() || store.integrity_mac_hex.is_none()) {
            log_error!(
                "SECURITY ALERT: skipping unsealed or unauthenticated PQ vault backup {} during key rotation",
                path.display()
            );
            continue;
        }
        if let Err(err) = store.unseal_secrets_with_key(network, old_key) {
            log_error!(
                "SECURITY ALERT: skipping unverifiable PQ vault backup {} during key rotation: {err}",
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

/// If `pq_vault.json` exists on disk with zero allocated vaults, realigns its master seed to the
/// wallet's restored HD seed so future PQ vaults remain covered by the restored recovery phrase.
/// Stores with existing vaults are never overwritten.
pub fn reset_empty_pq_vault_for_hd_restore(
    data_dir: &Path,
    wallet: &crate::wallet::Wallet,
) -> Result<(), String> {
    let Some(mut existing) = PqVaultStore::load(data_dir)? else {
        return Ok(());
    };
    if !existing.vaults.is_empty() {
        return Ok(());
    }
    if wallet.is_encrypted() {
        existing.unseal_with_wallet(wallet)?;
    }
    let Some(hd_seed) = wallet
        .derive_hd_pq_master_seed()
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };
    let mut fresh = PqVaultStore::from_seed(hd_seed.as_ref())?;
    fresh.hd_fingerprint_hex = wallet.hd_fingerprint_hex();
    fresh.save_with_wallet(data_dir, wallet)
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

/// Decodes a 12-, 15-, 18-, 21-, or 24-word BIP-39 English mnemonic and verifies its SHA-256 checksum.
/// Never echoes input words in error messages.
pub fn bip39_to_entropy(phrase: &str) -> Result<Vec<u8>, String> {
    let wordlist = bip39_wordlist();
    let mut raw_words: Vec<String> = phrase
        .split_whitespace()
        .map(|w| w.trim().to_ascii_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let (entropy_bytes, checksum_bits) = match raw_words.len() {
        24 => (32usize, 8usize),
        21 => (28usize, 7usize),
        18 => (24usize, 6usize),
        15 => (20usize, 5usize),
        12 => (16usize, 4usize),
        other => {
            for w in &mut raw_words {
                w.zeroize();
            }
            return Err(format!(
                "expected 12, 15, 18, 21, or 24 BIP-39 words, got {other} word(s)"
            ));
        }
    };

    let total_bits = raw_words.len() * 11;
    let total_bytes = total_bits.div_ceil(8);
    let mut buf = zeroize::Zeroizing::new(vec![0u8; total_bytes]);
    let mut bit_pos = 0usize;

    let mut parse_err: Option<String> = None;
    for (pos, word) in raw_words.iter().enumerate() {
        match wordlist.binary_search(&word.as_str()) {
            Ok(idx) => {
                for b in (0..11usize).rev() {
                    if ((idx >> b) & 1) != 0 {
                        buf[bit_pos / 8] |= 1u8 << (7 - (bit_pos % 8));
                    }
                    bit_pos += 1;
                }
            }
            Err(_) => {
                parse_err = Some(format!(
                    "word #{} is not in the BIP-39 English wordlist",
                    pos + 1
                ));
                break;
            }
        }
    }
    for w in &mut raw_words {
        w.zeroize();
    }
    if let Some(err) = parse_err {
        return Err(err);
    }

    let mut entropy = buf[..entropy_bytes].to_vec();
    let expected_hash = sha256(&entropy)[0];
    let checksum_mask = 0xffu8 << (8 - checksum_bits);
    let actual_checksum = buf[entropy_bytes] & checksum_mask;
    let expected_checksum = expected_hash & checksum_mask;

    if actual_checksum != expected_checksum {
        entropy.zeroize();
        return Err(
            "invalid BIP-39 seed phrase checksum (check word order and spelling)".to_string(),
        );
    }
    Ok(entropy)
}

/// Parses user-supplied PQ recovery seed input as either a BIP-39 24-word (or legacy 12-word)
/// phrase OR a 16..=64-byte hex seed (new seeds are always 32 bytes / 24 words).
pub fn parse_pq_seed_input(input: &str) -> Result<Vec<u8>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("PQ seed cannot be empty".to_string());
    }
    if trimmed.contains(char::is_whitespace) {
        return bip39_to_entropy(trimmed);
    }
    let raw = crate::ssp::hex_decode(trimmed).map_err(|_| {
        "invalid PQ seed (paste a 24-word BIP-39 phrase or a 64-character hex seed)".to_string()
    })?;
    if raw.len() < 16 || raw.len() > 64 {
        return Err(format!(
            "hex PQ seed must be 16 to 64 bytes (32 bytes / 64 hex chars recommended), got {} bytes",
            raw.len()
        ));
    }
    Ok(raw)
}

// ---------------------------------------------------------------------------
// Dedicated Post-Quantum Vault Store (`pq_vault.json`, independent of SSP)
// ---------------------------------------------------------------------------

const PQ_VAULT_MAC_DOMAIN: &[u8] = b"fluxd-pq-vault-mac-v1";

/// Non-secret, mutable bookkeeping shared by both vault stores. Like pending
/// txids this is outside the key MAC so a locked wallet can update it. Treat
/// every locator as a hint and verify the actual spend against chainstate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct VaultSpend {
    pub preimage_exposed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exposed_branches: Vec<crate::pq_timelock::TimelockSpendBranch>,
    /// Retain the input set across eviction and disconnect so a later
    /// replacement can be identified independently of the local txid.
    pub attempted_txid: Option<String>,
    pub inputs: Vec<VaultInput>,
    pub confirmed_height: Option<u32>,
    pub confirmed_block_hash: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VaultInput {
    pub txid: String,
    pub index: u32,
    pub height: Option<u32>,
}

impl VaultSpend {
    pub fn expose(&mut self, branch: Option<crate::pq_timelock::TimelockSpendBranch>) {
        self.preimage_exposed = true;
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

    pub fn generate_new() -> Result<Self, String> {
        let seed = crate::crypto_rng::random_array::<32>()?;
        Self::from_seed(seed.as_ref())
    }

    pub fn from_seed(seed: &[u8]) -> Result<Self, String> {
        if seed.len() != 32 {
            return Err("PQ master seed must be exactly 32 bytes (256-bit entropy)".to_string());
        }
        Self::from_seed_for_recovery(seed)
    }

    /// Reconstructs a PQ store from a recovery seed (accepts 32-byte canonical seeds as well as
    /// legacy 16..=64-byte backups so existing users can always restore their addresses).
    pub fn from_seed_for_recovery(seed: &[u8]) -> Result<Self, String> {
        if seed.len() < 16 || seed.len() > 64 {
            return Err("PQ recovery seed must be between 16 and 64 bytes".to_string());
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

    /// Writes a timestamped `0o600` backup of this store before any destructive rotation/switch.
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

    /// Returns the canonical 24-word BIP-39 mnemonic for this store's 256-bit seed.
    pub fn mnemonic_24(&self) -> Result<Vec<&'static str>, String> {
        let raw = zeroize::Zeroizing::new(self.master_seed_bytes()?);
        if raw.len() != 32 {
            return Err("PQ master seed is not 32 bytes (256 bits)".to_string());
        }
        let mut arr = zeroize::Zeroizing::new([0u8; 32]);
        arr.copy_from_slice(&raw);
        Ok(entropy_to_bip39_24(&arr))
    }

    /// Rotates to a brand-new CSPRNG 256-bit PQ seed. Preserves any legacy random PQ vaults
    /// (whose keys live in `wallet.dat`) and resets deterministic derivation indices to 0.
    pub fn rotate_new_seed(&mut self) -> Result<(), String> {
        let seed = crate::crypto_rng::random_array::<32>()?;
        self.master_seed_hex.zeroize();
        self.master_seed_hex = crate::ssp::hex_encode(seed.as_ref());
        self.hd_fingerprint_hex = None;
        self.next_single_index = 0;
        self.next_multisig_index = 0;
        self.vaults.retain(|v| v.derivation_index.is_none());
        let retained: std::collections::HashSet<_> =
            self.vaults.iter().map(|v| &v.address).collect();
        self.spends.retain(|address, _| retained.contains(address));
        Ok(())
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

    /// Loads `pq_vault.json`, transparently migrating any PQ vaults that previously lived inside
    /// Read-only view of PQ vaults without mutating `pq_vault.json` or `ssp_vault.json`.
    /// Propagates parse/IO errors on either file instead of treating corruption as absence.
    pub fn load_readonly(data_dir: &Path) -> Result<Option<Self>, String> {
        if let Some(existing) = Self::load(data_dir)? {
            return Ok(Some(existing));
        }
        let Some(mut ssp) = crate::ssp::SspVaultState::load(data_dir)? else {
            return Ok(None);
        };
        if ssp.pq_vaults.is_empty() {
            return Ok(None);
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

    /// Loads `pq_vault.json`, transparently migrating any legacy PQ vaults stored inside
    /// `ssp_vault.json` into a dedicated `pq_vault.json` with its own independent 256-bit seed.
    /// Callers must hold `pq_vault_lock` then `ssp_vault_lock`.
    pub fn load_or_migrate(data_dir: &Path) -> Result<Option<Self>, String> {
        if let Some(existing) = Self::load(data_dir)? {
            return Ok(Some(existing));
        }
        let Some(mut ssp) = crate::ssp::SspVaultState::load(data_dir)? else {
            return Ok(None);
        };
        if ssp.pq_vaults.is_empty() {
            return Ok(None);
        }
        if ssp.is_sealed() {
            return Err(
                "ssp_vault.json contains encrypted secrets; unlock wallet and use wallet-aware migration"
                    .to_string(),
            );
        }

        let has_det = ssp.pq_vaults.iter().any(|v| v.derivation_index.is_some());
        let mut store = if has_det {
            // Preserve the seed that derived already-created deterministic PQ vaults.
            let mut seed = ssp.master_seed_bytes()?;
            let mut s = Self::from_seed_for_recovery(&seed)?;
            seed.zeroize();
            s.next_single_index = ssp.next_pq_single_index;
            s.next_multisig_index = ssp.next_pq_multisig_index;
            s
        } else {
            // Only legacy random vaults existed — give PQ its own independent 256-bit seed!
            Self::generate_new()?
        };

        store.vaults = std::mem::take(&mut ssp.pq_vaults);
        ssp.next_pq_single_index = 0;
        ssp.next_pq_multisig_index = 0;
        store.save(data_dir)?;
        ssp.save(data_dir)?;
        Ok(Some(store))
    }

    /// Loads and unseals `pq_vault.json` using `wallet`, or generates and persists a new store
    /// sealed with `wallet` when encrypted. Never writes plaintext secrets for an encrypted wallet.
    /// Callers must hold `pq_vault_lock` -> `ssp_vault_lock` -> `wallet`.
    pub fn load_or_create_with_wallet(
        data_dir: &Path,
        wallet: &crate::wallet::Wallet,
    ) -> Result<Self, String> {
        if let Some(existing) = Self::load_or_migrate_with_wallet(data_dir, wallet)? {
            return Ok(existing);
        }
        if wallet.is_encrypted() {
            wallet.require_unlocked_ref().map_err(|e| e.to_string())?;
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

    /// Loads and unseals `pq_vault.json`, transparently migrating any legacy PQ vaults from
    /// `ssp_vault.json` while respecting wallet encryption on both files. Propagates
    /// corrupt/unreadable SSP file errors instead of treating them as an absent migration source.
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
            let mut seed = ssp.master_seed_bytes()?;
            let mut s = Self::from_seed_for_recovery(&seed)?;
            seed.zeroize();
            s.hd_fingerprint_hex = ssp.hd_fingerprint_hex.clone();
            s.next_single_index = ssp.next_pq_single_index;
            s.next_multisig_index = ssp.next_pq_multisig_index;
            s
        } else if let Some(hd_pq_seed) = wallet
            .derive_hd_pq_master_seed()
            .map_err(|e| e.to_string())?
        {
            let mut s = Self::from_seed(hd_pq_seed.as_ref())?;
            s.hd_fingerprint_hex = wallet.hd_fingerprint_hex();
            s
        } else {
            Self::generate_new()?
        };
        store.vaults = std::mem::take(&mut ssp.pq_vaults);
        ssp.next_pq_single_index = 0;
        ssp.next_pq_multisig_index = 0;
        store.save_with_wallet(data_dir, wallet)?;
        ssp.save_with_wallet(data_dir, wallet)?;
        Ok(Some(store))
    }

    pub fn load_or_create(data_dir: &Path) -> Result<Self, String> {
        if let Some(existing) = Self::load_or_migrate(data_dir)? {
            return Ok(existing);
        }
        let fresh = Self::generate_new()?;
        fresh.save(data_dir)?;
        Ok(fresh)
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

    pub fn allocate_deterministic_single(
        &mut self,
        network: Network,
        created_at: u64,
    ) -> Result<(PqVaultSpec, crate::ssp::PqVaultRecord), String> {
        let mut seed = self.master_seed_bytes()?;
        let idx = self.next_single_index;
        let res = derive_pq_single_vault(&seed, idx, network);
        seed.zeroize();
        let (spec, _sk) = res?;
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
        let mut seed = self.master_seed_bytes()?;
        let idx = self.next_multisig_index;
        let res = derive_pq_multisig_vault(&seed, idx, network);
        seed.zeroize();
        let (spec, _sks) = res?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::upgrades::{current_epoch_branch_id, UpgradeIndex};
    use fluxd_primitives::address::address_to_script_pubkey;
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{TxIn, TxOut, SAPLING_VERSION_GROUP_ID};

    fn sample_sapling_spend_tx(dest_script: Vec<u8>, value: i64) -> Transaction {
        Transaction {
            f_overwintered: true,
            version: 4,
            version_group_id: SAPLING_VERSION_GROUP_ID,
            vin: vec![TxIn {
                prevout: OutPoint {
                    hash: [0x42; 32],
                    index: 0,
                },
                script_sig: Vec::new(),
                sequence: 0xffff_fffe,
            }],
            vout: vec![TxOut {
                value,
                script_pubkey: dest_script,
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
        }
    }

    #[test]
    fn pq_vault_roundtrip_passes_full_standard_script_verification() {
        let secp = Secp256k1::new();
        let sk = SecretKey::from_slice(&[0x11; 32]).expect("secret key");
        let pk = PublicKey::from_secret_key(&secp, &sk).serialize();
        let preimage = [0x99; 32];

        let vault =
            generate_pq_vault_with_preimage(&pk, preimage, Network::Mainnet).expect("vault");
        assert!(
            vault.address.starts_with("t3"),
            "mainnet P2SH vault must start with t3, got {}",
            vault.address
        );
        assert_eq!(vault.redeem_script.len(), PQ_VAULT_REDEEM_SCRIPT_LEN);
        assert_eq!(
            address_to_script_pubkey(&vault.address, Network::Mainnet).expect("spk"),
            vault.script_pubkey
        );
        assert_eq!(
            parse_pq_vault_redeem_script(&vault.redeem_script),
            Some((vault.commit_hash, pk))
        );

        let params = fluxd_consensus::params::chain_params(Network::Mainnet);
        let test_height =
            params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height + 10;
        let branch_id = current_epoch_branch_id(test_height, &params.consensus.upgrades);
        let mut tx = sample_sapling_spend_tx(vault.script_pubkey.clone(), 99_990_000);
        sign_pq_vault_input(
            &mut tx,
            0,
            100_000_000,
            branch_id,
            &sk,
            &preimage,
            &vault.redeem_script,
        )
        .expect("sign and verify PQ vault spend");

        // Must be compact & well below C++ fluxd's 1,650-byte standard scriptSig limit.
        assert!(tx.vin[0].script_sig.len() < 200);

        verify_script(
            &tx.vin[0].script_sig,
            &vault.script_pubkey,
            &tx,
            0,
            100_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            branch_id,
        )
        .expect("full standard verification");

        // Tampering with preimage in scriptSig must fail OP_SHA256 + OP_EQUALVERIFY!
        let mut bad_tx = tx.clone();
        let sig_len = bad_tx.vin[0].script_sig[0] as usize;
        bad_tx.vin[0].script_sig[1 + sig_len + 1] ^= 0x01;
        assert!(verify_script(
            &bad_tx.vin[0].script_sig,
            &vault.script_pubkey,
            &bad_tx,
            0,
            100_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            branch_id,
        )
        .is_err());

        // Wrong signing key must fail even with valid preimage!
        let wrong_sk = SecretKey::from_slice(&[0x22; 32]).expect("wrong key");
        let mut tx2 = sample_sapling_spend_tx(vault.script_pubkey.clone(), 99_990_000);
        assert!(sign_pq_vault_input(
            &mut tx2,
            0,
            100_000_000,
            branch_id,
            &wrong_sk,
            &preimage,
            &vault.redeem_script,
        )
        .is_err());
    }

    #[test]
    fn pq_multisig_2of2_roundtrip_passes_full_standard_verification() {
        let secp = Secp256k1::new();
        let sk_a = SecretKey::from_slice(&[0x31; 32]).expect("sk_a");
        let sk_b = SecretKey::from_slice(&[0x77; 32]).expect("sk_b");
        let pk_a = PublicKey::from_secret_key(&secp, &sk_a).serialize();
        let pk_b = PublicKey::from_secret_key(&secp, &sk_b).serialize();
        let pre_a = [0xa1; 32];
        let pre_b = [0xb2; 32];

        // Deterministic regardless of argument order (pk_a, pk_b) vs (pk_b, pk_a).
        let v1 =
            generate_pq_multisig_vault_with_preimages(&pk_a, pre_a, &pk_b, pre_b, Network::Mainnet)
                .expect("v1");
        let v2 =
            generate_pq_multisig_vault_with_preimages(&pk_b, pre_b, &pk_a, pre_a, Network::Mainnet)
                .expect("v2");
        assert_eq!(v1.address, v2.address);
        assert_eq!(v1.redeem_script, v2.redeem_script);
        assert!(v1.address.starts_with("t3"));
        assert_eq!(v1.redeem_script.len(), PQ_MULTISIG_REDEEM_SCRIPT_LEN);

        let params = fluxd_consensus::params::chain_params(Network::Mainnet);
        let test_height =
            params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height + 10;
        let branch_id = current_epoch_branch_id(test_height, &params.consensus.upgrades);

        let mut tx = sample_sapling_spend_tx(v1.script_pubkey.clone(), 99_990_000);
        let (pka_out, siga) =
            sign_pq_multisig_partial(&tx, 0, 100_000_000, branch_id, &sk_a, &v1.redeem_script)
                .expect("sig A");
        let (pkb_out, sigb) =
            sign_pq_multisig_partial(&tx, 0, 100_000_000, branch_id, &sk_b, &v1.redeem_script)
                .expect("sig B");

        // Deliberately pass signatures & preimages in reversed order to verify automatic sorting.
        assemble_pq_multisig_input(
            &mut tx,
            0,
            100_000_000,
            branch_id,
            (&pkb_out, &sigb),
            (&pka_out, &siga),
            &pre_b,
            &pre_a,
            &v1.redeem_script,
        )
        .expect("assemble and verify 2-of-2 PQ multisig");

        // Compact & 100% standard on live Flux mainnet (<< 1,650 B scriptSig limit).
        assert!(tx.vin[0].script_sig.len() < 400);

        verify_script(
            &tx.vin[0].script_sig,
            &v1.script_pubkey,
            &tx,
            0,
            100_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            branch_id,
        )
        .expect("full standard verification");

        // Wrong preimage B must fail even with BOTH valid ECDSA signatures!
        let mut bad_pre = pre_b;
        bad_pre[0] ^= 0xff;
        let mut tx_bad = sample_sapling_spend_tx(v1.script_pubkey.clone(), 99_990_000);
        assert!(assemble_pq_multisig_input(
            &mut tx_bad,
            0,
            100_000_000,
            branch_id,
            (&pka_out, &siga),
            (&pkb_out, &sigb),
            &pre_a,
            &bad_pre,
            &v1.redeem_script,
        )
        .is_err());

        // Single signature duplicated must fail even with BOTH valid preimages!
        let mut tx_dup = sample_sapling_spend_tx(v1.script_pubkey.clone(), 99_990_000);
        assert!(assemble_pq_multisig_input(
            &mut tx_dup,
            0,
            100_000_000,
            branch_id,
            (&pka_out, &siga),
            (&pka_out, &siga),
            &pre_a,
            &pre_b,
            &v1.redeem_script,
        )
        .is_err());
    }

    #[test]
    fn deterministic_pq_vaults_reproduce_identically_and_sign_cleanly() {
        let seed = [0x42u8; 32];
        let branch_id = 0x76b8_09bb;

        // 1-of-1 deterministic reproducibility + full spend verification
        let (v0_a, sk0_a) = derive_pq_single_vault(&seed, 0, Network::Mainnet).expect("derive 0a");
        let (v0_b, sk0_b) = derive_pq_single_vault(&seed, 0, Network::Mainnet).expect("derive 0b");
        let (v1, _) = derive_pq_single_vault(&seed, 1, Network::Mainnet).expect("derive 1");
        assert_eq!(v0_a.address, v0_b.address);
        assert_eq!(v0_a.preimage, v0_b.preimage);
        assert_eq!(v0_a.redeem_script, v0_b.redeem_script);
        assert_eq!(sk0_a.secret_bytes(), sk0_b.secret_bytes());
        assert_ne!(v0_a.address, v1.address);
        assert_ne!(v0_a.preimage, v1.preimage);

        let mut tx = sample_sapling_spend_tx(v0_a.script_pubkey.clone(), 99_990_000);
        sign_pq_vault_input(
            &mut tx,
            0,
            100_000_000,
            branch_id,
            &sk0_a,
            &v0_a.preimage,
            &v0_a.redeem_script,
        )
        .expect("sign deterministic 1-of-1");
        verify_script(
            &tx.vin[0].script_sig,
            &v0_a.script_pubkey,
            &tx,
            0,
            100_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            branch_id,
        )
        .expect("verify deterministic 1-of-1");

        // 2-of-2 deterministic reproducibility + full spend verification
        let (m0_a, [msk0, msk1]) =
            derive_pq_multisig_vault(&seed, 0, Network::Mainnet).expect("derive 2of2 a");
        let (m0_b, _) =
            derive_pq_multisig_vault(&seed, 0, Network::Mainnet).expect("derive 2of2 b");
        assert_eq!(m0_a.address, m0_b.address);
        assert_eq!(m0_a.preimages_sorted, m0_b.preimages_sorted);
        assert_eq!(m0_a.redeem_script, m0_b.redeem_script);

        let mut mtx = sample_sapling_spend_tx(m0_a.script_pubkey.clone(), 99_990_000);
        let (pk0, sig0) =
            sign_pq_multisig_partial(&mtx, 0, 100_000_000, branch_id, &msk0, &m0_a.redeem_script)
                .expect("sig0");
        let (pk1, sig1) =
            sign_pq_multisig_partial(&mtx, 0, 100_000_000, branch_id, &msk1, &m0_a.redeem_script)
                .expect("sig1");
        assemble_pq_multisig_input(
            &mut mtx,
            0,
            100_000_000,
            branch_id,
            (&pk0, &sig0),
            (&pk1, &sig1),
            &m0_a.preimages_sorted[0],
            &m0_a.preimages_sorted[1],
            &m0_a.redeem_script,
        )
        .expect("assemble deterministic 2-of-2");
        verify_script(
            &mtx.vin[0].script_sig,
            &m0_a.script_pubkey,
            &mtx,
            0,
            100_000_000,
            STANDARD_SCRIPT_VERIFY_FLAGS,
            branch_id,
        )
        .expect("verify deterministic 2-of-2");
    }

    #[test]
    fn bip39_24_word_matches_official_test_vectors_and_validates_checksum() {
        // Official BIP-39 vector: 32 zero bytes -> 23x "abandon" + "art"
        let zeros = [0u8; 32];
        let words_zero = entropy_to_bip39_24(&zeros);
        assert_eq!(words_zero.len(), 24);
        assert_eq!(
            words_zero.join(" "),
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon art"
        );
        assert_eq!(
            bip39_to_entropy(&words_zero.join(" ")).expect("decode zeros"),
            zeros.to_vec()
        );

        // Official BIP-39 vector: 0x7f repeated 32 times
        let sevens = [0x7fu8; 32];
        let words_7f = entropy_to_bip39_24(&sevens);
        assert_eq!(
            words_7f.join(" "),
            "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title"
        );
        assert_eq!(
            parse_pq_seed_input(&words_7f.join(" ")).expect("parse words"),
            sevens.to_vec()
        );
        assert_eq!(
            parse_pq_seed_input(&"7f".repeat(32)).expect("parse hex"),
            sevens.to_vec()
        );

        // Corrupted last word fails SHA-256 checksum check
        let bad = words_zero[..23].join(" ") + " abandon";
        assert!(bip39_to_entropy(&bad).is_err());
    }

    #[test]
    fn pq_vault_store_migrates_legacy_records_from_ssp_with_independent_seed() {
        let dir =
            std::env::temp_dir().join(format!("fluxd-pq-migrate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut ssp = crate::ssp::SspVaultState::generate_new(None).unwrap();
        let ssp_seed = ssp.master_seed_hex.clone();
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

        let pq = PqVaultStore::load_or_migrate(&dir)
            .unwrap()
            .expect("migrated pq store");
        assert_ne!(
            pq.master_seed_hex, ssp_seed,
            "migrated legacy PQ vaults must get an independent PQ master seed"
        );
        assert_eq!(pq.vaults.len(), 1);
        assert_eq!(pq.vaults[0].address, "t3LegacyTestAddr");
        assert_eq!(pq.mnemonic_24().unwrap().len(), 24);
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

        // Freshly created stores still strictly generate 256-bit (24-word) seeds.
        let fresh = PqVaultStore::generate_new().expect("generate fresh");
        assert_eq!(fresh.mnemonic_24().expect("24 words").len(), 24);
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
        assert!(
            PqVaultStore::load_or_migrate(&dir).is_err(),
            "corrupt ssp_vault.json must block migration instead of returning None"
        );
        assert!(
            !PqVaultStore::path_for(&dir).exists(),
            "corrupt ssp_vault.json must not cause fresh pq_vault.json creation"
        );

        let wallet = crate::wallet::Wallet::load_or_create(&dir, Network::Mainnet).unwrap();
        assert!(
            PqVaultStore::load_or_create_with_wallet(&dir, &wallet).is_err(),
            "corrupt ssp_vault.json must block load_or_create_with_wallet"
        );
        assert!(!PqVaultStore::path_for(&dir).exists());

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

        wallet
            .walletpassphrase("strong-test-passphrase-1234", 60)
            .expect("unlock wallet");

        let migrated = PqVaultStore::load_or_create_with_wallet(&dir, &wallet)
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

        // Fresh PQ store defaults to the domain-separated HD sub-seed.
        let expected_hd_pq = wallet.derive_hd_pq_master_seed().unwrap().unwrap();
        let store = PqVaultStore::load_or_create_with_wallet(&dir, &wallet).expect("create pq");
        assert_eq!(
            store.master_seed_hex,
            crate::ssp::hex_encode(&*expected_hd_pq)
        );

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
        assert!(PqVaultStore::load_or_create_with_wallet(&dir, &wallet).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bip39_word_lookup_and_prefix_suggestions() {
        assert!(is_valid_bip39_word("abandon"));
        assert!(is_valid_bip39_word("ABANDON"));
        assert!(is_valid_bip39_word("  zoo "));
        assert!(!is_valid_bip39_word(""));
        assert!(!is_valid_bip39_word("notabipword"));

        // Exact unique prefix match returns a single word.
        assert_eq!(bip39_word_suggestions("aband", 5), vec!["abandon"]);
        // Case-insensitive & capped to max count.
        let a_words = bip39_word_suggestions("AB", 3);
        assert_eq!(a_words.len(), 3);
        assert_eq!(a_words[0], "abandon");
        assert!(a_words.iter().all(|w| w.starts_with("ab")));
        // Empty or unknown prefix returns empty suggestions.
        assert!(bip39_word_suggestions("", 5).is_empty());
        assert!(bip39_word_suggestions("zzzzz", 5).is_empty());
    }
}
