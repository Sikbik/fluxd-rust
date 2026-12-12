//! Single-use hash-locked P2SH vaults. The legacy `pq` filenames, derivation
//! domains, RPCs and command names remain stable for existing wallets.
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

use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_crypto::hmac_sha256;
use fluxd_primitives::address::script_pubkey_to_address;
use fluxd_primitives::hash::{hash160, sha256};
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{verify_script, STANDARD_SCRIPT_VERIFY_FLAGS};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
use secp256k1::{Message, PublicKey, SecretKey};
use zeroize::Zeroize;

pub const PQ_VAULT_PREIMAGE_LEN: usize = 32;
pub const PQ_VAULT_REDEEM_SCRIPT_LEN: usize = 70;
pub const PQ_MULTISIG_REDEEM_SCRIPT_LEN: usize = 141;

const OP_0: u8 = 0x00;
const OP_2: u8 = 0x52;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_SHA256: u8 = 0xa8;
const OP_HASH160: u8 = 0xa9;
const OP_EQUAL: u8 = 0x87;
const OP_CHECKSIG: u8 = 0xac;
const OP_CHECKMULTISIG: u8 = 0xae;
const OP_PUSHDATA1: u8 = 0x4c;

/// A newly generated single-use Hash Vault (standard P2SH).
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

/// Builds the canonical 70-byte Hash Vault redeem script:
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

/// Parses a canonical 70-byte Hash Vault redeem script back into `(commit_hash, pubkey)`.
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
        .ok_or_else(|| "failed to encode hash vault P2SH address".to_string())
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

/// Deterministically derives a 1-of-1 Hash Vault (both 256-bit SHA-256 preimage and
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
    let secp = fluxd_crypto::crypto_rng::randomized_secp();
    let pk = PublicKey::from_secret_key(secp, &sk).serialize();
    let spec = generate_pq_vault_with_preimage(&pk, preimage, network)?;
    Ok((spec, sk))
}

/// Derives two signing keys and two SHA-256 preimages from one master seed.
/// Domain separation gives distinct values. Anyone holding this seed can
/// reconstruct all four values without an independent cosigner.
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
    let secp = fluxd_crypto::crypto_rng::randomized_secp();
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

/// Generates a fresh single-use Hash Vault bound to `pubkey` with a CSPRNG 256-bit preimage.
pub fn generate_pq_vault(pubkey: &[u8; 33], network: Network) -> Result<PqVaultSpec, String> {
    let preimage = fluxd_crypto::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()?;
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
        .ok_or_else(|| "failed to encode hash vault P2SH address".to_string())?;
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

/// Signs input `input_index` of `tx` spending a Hash Vault UTXO and self-verifies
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
        .ok_or_else(|| "redeem script is not a canonical Hash Vault".to_string())?;

    let actual_commit = sha256(preimage);
    if actual_commit != expected_commit {
        return Err("Hash vault preimage does not match commit hash in redeem script".to_string());
    }

    let secp = fluxd_crypto::crypto_rng::randomized_secp();
    let derived_pubkey = PublicKey::from_secret_key(secp, secret_key).serialize();
    if derived_pubkey != expected_pubkey {
        return Err("signing key does not match pubkey in hash vault redeem script".to_string());
    }

    let sighash = signature_hash(
        tx,
        Some(input_index),
        redeem_script,
        amount,
        SighashType(SIGHASH_ALL),
        consensus_branch_id,
    )
    .map_err(|err| format!("failed to compute hash vault sighash: {err}"))?;

    let msg = Message::from_digest(sighash);
    let mut sig = fluxd_crypto::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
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
    .map_err(|err| format!("Hash vault self-verification failed: {err:?}"))?;

    Ok(())
}

/// 2-of-2 Hash Vault multisig specification.
///
/// ## Redeem Script (141 bytes — 100% standard on live Flux mainnet & C++ `fluxd` v9.1.0)
/// ```text
/// OP_SHA256 <32B commit_1> OP_EQUALVERIFY
/// OP_SHA256 <32B commit_2> OP_EQUALVERIFY
/// OP_2 <33B sorted_pk1> <33B sorted_pk2> OP_2 OP_CHECKMULTISIG
/// ```
///
/// Spending requires two ECDSA signatures and both preimages. The standard
/// deterministic wallet derives both sides from a single seed. SSP uses a
/// separate mobile cosigner. All provided preimages are visible on broadcast.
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

/// Builds the canonical 141-byte 2-of-2 hash-locked multisig redeem script.
/// Keys and their paired commitments are sorted lexicographically by compressed pubkey.
pub fn build_pq_multisig_redeem_script(
    pk_a: &[u8; 33],
    commit_a: &Hash256,
    pk_b: &[u8; 33],
    commit_b: &Hash256,
) -> Result<Vec<u8>, String> {
    if pk_a == pk_b {
        return Err("2-of-2 hash vault requires two distinct public keys".to_string());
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

/// Generates a fresh 2-of-2 hash-locked multisig Vault with two CSPRNG 256-bit preimages.
pub fn generate_pq_multisig_vault(
    pk_a: &[u8; 33],
    pk_b: &[u8; 33],
    network: Network,
) -> Result<PqMultisigVaultSpec, String> {
    let preimage_a = fluxd_crypto::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()?;
    let preimage_b = fluxd_crypto::crypto_rng::random_array::<PQ_VAULT_PREIMAGE_LEN>()?;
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
        .ok_or_else(|| "failed to encode 2-of-2 hash vault P2SH address".to_string())?;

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
        .ok_or_else(|| "redeem script is not a canonical 2-of-2 hash vault".to_string())?;
    let secp = fluxd_crypto::crypto_rng::randomized_secp();
    let signer_pk = PublicKey::from_secret_key(secp, secret_key).serialize();
    if signer_pk != parsed.pubkeys[0] && signer_pk != parsed.pubkeys[1] {
        return Err("signing key is not one of the two keys in this 2-of-2 hash vault".to_string());
    }

    let sighash = signature_hash(
        tx,
        Some(input_index),
        redeem_script,
        amount,
        SighashType(SIGHASH_ALL),
        consensus_branch_id,
    )
    .map_err(|err| format!("failed to compute 2-of-2 hash vault sighash: {err}"))?;

    let msg = Message::from_digest(sighash);
    let mut sig = fluxd_crypto::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
    sig.normalize_s();
    let mut sig_bytes = sig.serialize_der().to_vec();
    sig_bytes.push(SIGHASH_ALL as u8);
    Ok((signer_pk, sig_bytes))
}

/// Assembles the final push-only `scriptSig` for a 2-of-2 hash-locked multisig Vault input from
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
        .ok_or_else(|| "redeem script is not a canonical 2-of-2 hash vault".to_string())?;

    // Order signatures to match [sorted_pk1, sorted_pk2].
    let (ordered_sig1, ordered_sig2) =
        if *sig_a.0 == parsed.pubkeys[0] && *sig_b.0 == parsed.pubkeys[1] {
            (sig_a.1, sig_b.1)
        } else if *sig_b.0 == parsed.pubkeys[0] && *sig_a.0 == parsed.pubkeys[1] {
            (sig_b.1, sig_a.1)
        } else {
            return Err(
                "signatures do not cover both public keys in this 2-of-2 hash vault".to_string(),
            );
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
            "preimages do not match both SHA-256 commitments in this 2-of-2 hash vault".to_string(),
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
    .map_err(|err| format!("2-of-2 hash vault self-verification failed: {err:?}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::upgrades::{current_epoch_branch_id, UpgradeIndex};
    use fluxd_primitives::address::address_to_script_pubkey;
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{TxIn, TxOut, SAPLING_VERSION_GROUP_ID};
    use secp256k1::Secp256k1;

    #[test]
    fn single_and_multisig_derivation_match_fixed_addresses_and_scripts() {
        // Public seed 00..1f, big-endian index. Expected commitments and
        // addresses were calculated separately with Python hmac, hashlib
        // and OpenSSL compressed secp256k1 public keys.
        let seed: [u8; 32] = std::array::from_fn(|i| i as u8);
        for (index, address, script_hash, multi_address, multi_hash) in [
            (
                0x00000000,
                "t3S7NBMGrqN8NosQXfaZLUJ17zf4FMN9uh6",
                "e0c4893899f1f1439f5220a75d3dd4fff06a881770efeba3ef8864d78e4d5894",
                "t3ceSmwjBE2cpYgWL1PNu8SUh6CG6g4y6dj",
                "866215e57d3c6e4fea4350a23e02aae730330493614348ac9db25052b5d6751e",
            ),
            (
                0x01020304,
                "t3g2ytVxrKvyub9Xt2U6XF4883pgk9TRSRT",
                "3f67996bbee91b0550ffb09bf1b7b3a6c7106e563d643a0fcfb0e50d92cfcc6a",
                "t3Rw8966eVhMmGFLqBnv9jxq8bNeKuvFu7U",
                "2bf4656ba195389377acb646cee7e994567e54dbaf350c729804e0d07079d588",
            ),
        ] {
            let (single, _) = derive_pq_single_vault(&seed, index, Network::Mainnet).unwrap();
            assert_eq!(single.address, address);
            assert_eq!(
                fluxd_primitives::hash::hex_encode(&sha256(&single.redeem_script)),
                script_hash
            );
            assert_eq!(sha256(&single.preimage), single.commit_hash);
            let (multi, _) = derive_pq_multisig_vault(&seed, index, Network::Mainnet).unwrap();
            assert_eq!(multi.address, multi_address);
            assert_eq!(
                fluxd_primitives::hash::hex_encode(&sha256(&multi.redeem_script)),
                multi_hash
            );
            for (opening, commit) in multi.preimages_sorted.iter().zip(&multi.commits_sorted) {
                assert_eq!(&sha256(opening), commit);
            }
        }
    }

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
        .expect("sign and verify hash vault spend");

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
        .expect("assemble and verify 2-of-2 hash vault");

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
}
