//! 2-of-2 Mobile Multisig (SSP-Compatible) & BIP 32/48 Engine.
//!
//! Independent clean-room Rust implementation wire-compatible with the SSP Key / SSP Relay
//! protocol (not affiliated with or endorsed by InFlux Technologies Limited):
//! - Standard BIP 32 hierarchical deterministic key derivation (`xprv`/`xpub`, `0x0488ADE4`/`0x0488B21E`)
//! - BIP 48 identity chain (`m/48'/0'/0'/2'`, `btc` P2WSH `wkIdentity` at `/10/0`, single-sig P2PKH `walletIdentity`)
//! - BIP 48 Flux chain (`m/48'/19167'/0'/0'`, lexicographically sorted 2-of-2 P2SH `t3...` at `/0/{idx}` and `/1/{idx}`)
//! - Compatible QR payloads (`btc:<xpub>`, `flux:<xpub>`, `flux:0-0:<partial_tx_hex>`)
//! - Compatible RA-4 Bitcoin signed-message relay authentication (`\x18Bitcoin Signed Message:\n`)
//! - Persistent `0o600` vault store (`ssp_vault.json`) for 2-of-2 pairing + PQ 1-of-1 & 2-of-2 vault records.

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
use zeroize::Zeroize;

use fluxd_crypto::hmac_sha512;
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
// Base58Check for BIP 32 xpub and Bitcoin P2PKH walletIdentity
// ---------------------------------------------------------------------------

pub use fluxd_primitives::address::base58check_encode;

pub fn base58check_decode(input: &str) -> Result<Vec<u8>, String> {
    use fluxd_primitives::AddressError;

    fluxd_primitives::address::base58check_decode(input)
        .map(|payload| payload.to_vec())
        .map_err(|err| match err {
            AddressError::InvalidLength => "base58check payload too short".to_string(),
            AddressError::InvalidChecksum => "invalid base58check checksum".to_string(),
            AddressError::InvalidCharacter | AddressError::UnknownPrefix => {
                "invalid base58 character".to_string()
            }
        })
}

// ---------------------------------------------------------------------------
// BIP 32 Extended Keys
// ---------------------------------------------------------------------------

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
        let secp = fluxd_crypto::crypto_rng::randomized_secp();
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
        let secp = fluxd_crypto::crypto_rng::randomized_secp();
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
    let sig = fluxd_crypto::crypto_rng::sign_ecdsa_recoverable_hedged_or_rfc6979(&msg, secret);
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
    let sig = fluxd_crypto::crypto_rng::sign_ecdsa_recoverable_hedged_or_rfc6979(&msg, secret);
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
    let secp = fluxd_crypto::crypto_rng::randomized_secp();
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
    let mut sig = fluxd_crypto::crypto_rng::sign_ecdsa_hedged(&msg, secret_key)?;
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
