//! Zero-fork quantum-resistant P2SH hash-vaults compatible with live Flux mainnet
//! and C++ `fluxd` v9.1.0.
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

use fluxd_consensus::params::Network;
use fluxd_consensus::Hash256;
use fluxd_primitives::address::script_pubkey_to_address;
use fluxd_primitives::hash::{hash160, sha256};
use fluxd_primitives::transaction::Transaction;
use fluxd_script::interpreter::{verify_script, STANDARD_SCRIPT_VERIFY_FLAGS};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
use rand::RngCore;
use secp256k1::{Message, PublicKey, Secp256k1, SecretKey};
use zeroize::Zeroize;

pub const PQ_VAULT_PREIMAGE_LEN: usize = 32;
pub const PQ_VAULT_REDEEM_SCRIPT_LEN: usize = 70;

const OP_EQUALVERIFY: u8 = 0x88;
const OP_SHA256: u8 = 0xa8;
const OP_HASH160: u8 = 0xa9;
const OP_EQUAL: u8 = 0x87;
const OP_CHECKSIG: u8 = 0xac;
const OP_PUSHDATA1: u8 = 0x4c;

/// A newly generated single-use quantum-resistant P2SH hash-vault.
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

/// Builds the canonical 70-byte PQ hash-vault redeem script:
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

/// Parses a canonical 70-byte PQ hash-vault redeem script back into `(commit_hash, pubkey)`.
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

/// Generates a fresh single-use PQ hash-vault bound to `pubkey` with a CSPRNG 256-bit preimage.
pub fn generate_pq_vault(pubkey: &[u8; 33], network: Network) -> Result<PqVaultSpec, String> {
    let mut preimage = [0u8; PQ_VAULT_PREIMAGE_LEN];
    rand::rngs::OsRng.fill_bytes(&mut preimage);
    generate_pq_vault_with_preimage(pubkey, preimage, network)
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

/// Signs input `input_index` of `tx` spending a PQ hash-vault UTXO and self-verifies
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
        .ok_or_else(|| "redeem script is not a canonical PQ hash-vault".to_string())?;

    let actual_commit = sha256(preimage);
    if actual_commit != expected_commit {
        return Err("PQ vault preimage does not match commit hash in redeem script".to_string());
    }

    let secp = Secp256k1::new();
    let derived_pubkey = PublicKey::from_secret_key(&secp, secret_key).serialize();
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
    let mut sig = secp.sign_ecdsa(&msg, secret_key);
    sig.normalize_s();
    let mut sig_bytes = sig.serialize_der().to_vec();
    sig_bytes.push(SIGHASH_ALL as u8);

    let mut script_sig = Vec::with_capacity(sig_bytes.len() + PQ_VAULT_PREIMAGE_LEN + redeem_script.len() + 6);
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
        let test_height = params.consensus.upgrades[UpgradeIndex::Acadia.as_usize()].activation_height + 10;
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
}
