use bellman::gadgets::multipack;
use bellman::groth16::{verify_proof, PreparedVerifyingKey, Proof};
use bls12_381::Bls12;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use fluxd_consensus::Hash256;
use fluxd_primitives::transaction::{
    JoinSplit, OutputDescription, SpendDescription, SproutProof, Transaction,
};
use fluxd_script::sighash::{signature_hash, SighashType, SIGHASH_ALL};
use group::{ff::Field, ff::PrimeField, Curve, GroupEncoding};
use rayon::prelude::*;
use sapling_crypto::{
    note::ExtractedNoteCommitment,
    value::{CommitmentSum, ValueCommitment},
};

use crate::ShieldedError;

pub struct ShieldedParams {
    pub(crate) spend_vk: PreparedVerifyingKey<Bls12>,
    pub(crate) output_vk: PreparedVerifyingKey<Bls12>,
    pub(crate) sprout_vk: PreparedVerifyingKey<Bls12>,
}

impl std::fmt::Debug for ShieldedParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShieldedParams").finish_non_exhaustive()
    }
}

pub fn verify_transaction(
    tx: &Transaction,
    branch_id: u32,
    params: &ShieldedParams,
) -> Result<(), ShieldedError> {
    let has_joinsplit = !tx.join_splits.is_empty();
    let has_sapling = !(tx.shielded_spends.is_empty() && tx.shielded_outputs.is_empty());
    if !has_joinsplit && !has_sapling {
        return Ok(());
    }

    let sighash = signature_hash(tx, None, &[], 0, SighashType(SIGHASH_ALL), branch_id)
        .map_err(|err| ShieldedError::Sighash(err.to_string()))?;

    if has_joinsplit {
        verify_joinsplit_signature(&tx.join_split_pub_key, &tx.join_split_sig, &sighash)?;
        if tx.join_splits.len() >= 2 {
            tx.join_splits.par_iter().try_for_each(|joinsplit| {
                verify_joinsplit_proof(joinsplit, &tx.join_split_pub_key, &params.sprout_vk)
            })?;
        } else {
            for joinsplit in &tx.join_splits {
                verify_joinsplit_proof(joinsplit, &tx.join_split_pub_key, &params.sprout_vk)?;
            }
        }
    }

    if has_sapling {
        verify_sapling(tx, &sighash, params)?;
    }

    Ok(())
}

pub fn hash256_le_bytes(hash: &Hash256) -> [u8; 32] {
    *hash
}

/// Exact small-order Ed25519 `R` encoding blacklist from libsodium 1.0.15
/// (`src/libsodium/crypto_sign/ed25519/ref10/open.c`, `_crypto_sign_ed25519_small_order`).
/// C++ `fluxd` pins libsodium 1.0.15, which compares `sig[0..32]` against these
/// exact 12 entries before verifying the Ed25519 equation.
const LIBSODIUM_1_0_15_SMALL_ORDER_BLACKLIST: [[u8; 32]; 12] = [
    // 0 (order 4)
    [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ],
    // 1 (order 1, identity)
    [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ],
    // 2707385501144840649318225287225658788936804267575313519463743609750303402022 (order 8)
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x05,
    ],
    // 55188659117513257062467267217118295137698188065244968500265048394206261417927 (order 8)
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0x7a,
    ],
    // p + 2707385501144840649318225287225658788936804267575313519463743609750303402022 (order 8)
    [
        0x13, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98,
        0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x85,
    ],
    // p + 55188659117513257062467267217118295137698188065244968500265048394206261417927 (order 8)
    [
        0xb4, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67,
        0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0xfa,
    ],
    // p - 1 (order 2)
    [
        0xec, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
    // p (order 4)
    [
        0xed, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
    // p + 1 (order 1)
    [
        0xee, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0x7f,
    ],
    // 2p - 1 (order 2)
    [
        0xd9, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff,
    ],
    // 2p (order 4)
    [
        0xda, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff,
    ],
    // 2p + 1 (order 1)
    [
        0xdb, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff,
    ],
];

/// Canonical compressed Jubjub basepoints for Sapling RedJubjub signatures,
/// matching `FixedGenerators::SpendingKeyGenerator` and
/// `FixedGenerators::ValueCommitmentRandomness` in `librustzcash 06da3b9a`.
const SPENDAUTHSIG_BASEPOINT_BYTES: [u8; 32] = [
    48, 181, 242, 170, 173, 50, 86, 48, 188, 221, 219, 206, 77, 103, 101, 109, 5, 253, 28, 194,
    208, 55, 187, 83, 117, 182, 233, 109, 158, 1, 161, 215,
];
const BINDINGSIG_BASEPOINT_BYTES: [u8; 32] = [
    139, 106, 11, 56, 185, 250, 174, 60, 59, 128, 59, 71, 176, 241, 70, 173, 80, 171, 34, 30, 110,
    42, 251, 230, 219, 222, 69, 203, 169, 211, 129, 237,
];
const REDJUBJUB_H_STAR_PERSONALIZATION: &[u8; 16] = b"Zcash_RedJubjubH";

#[derive(Clone, Copy, Debug)]
enum RedJubjubKind {
    SpendAuth,
    Binding,
}

fn redjubjub_basepoint(kind: RedJubjubKind) -> jubjub::ExtendedPoint {
    let bytes = match kind {
        RedJubjubKind::SpendAuth => SPENDAUTHSIG_BASEPOINT_BYTES,
        RedJubjubKind::Binding => BINDINGSIG_BASEPOINT_BYTES,
    };
    let affine: jubjub::AffinePoint = Option::from(jubjub::AffinePoint::from_bytes(bytes))
        .expect("canonical sapling redjubjub basepoint");
    jubjub::ExtendedPoint::from(affine)
}

fn redjubjub_h_star(r_bytes: &[u8; 32], vk_bytes: &[u8; 32], msg: &[u8]) -> jubjub::Scalar {
    let hash = blake2b_simd::Params::new()
        .hash_length(64)
        .personal(REDJUBJUB_H_STAR_PERSONALIZATION)
        .to_state()
        .update(r_bytes)
        .update(vk_bytes)
        .update(msg)
        .finalize();
    jubjub::Scalar::from_bytes_wide(hash.as_array())
}

/// Verifies a Sapling RedJubjub signature with pre-ZIP-216 point decoding parity
/// matching C++ `fluxd`'s pinned `librustzcash 06da3b9a`:
/// - Decodes `vk` and `R` with `from_bytes_pre_zip216_compatibility` (accepting
///   non-canonical sign bit 1 when `u == 0`, i.e. `(0, +1)` and `(0, -1)`).
/// - Hashes the original raw `Rbar || vk_bytes || msg` with BLAKE2b-512
///   (`Zcash_RedJubjubH`).
/// - Enforces strict canonical `S < L` via `jubjub::Scalar::from_bytes`.
/// - Checks the cofactor equation `[8]([S]B - R - [c]VK) == identity`.
fn verify_redjubjub_pre_zip216(
    kind: RedJubjubKind,
    vk_bytes: &[u8; 32],
    sig: &[u8; 64],
    msg: &[u8],
) -> Result<(), ShieldedError> {
    let vk_affine: jubjub::AffinePoint = Option::from(
        jubjub::AffinePoint::from_bytes_pre_zip216_compatibility(*vk_bytes),
    )
    .ok_or(ShieldedError::InvalidTransaction(
        "invalid redjubjub verification key",
    ))?;
    let vk_point = jubjub::ExtendedPoint::from(vk_affine);

    let mut r_bytes = [0u8; 32];
    r_bytes.copy_from_slice(&sig[..32]);
    let mut s_bytes = [0u8; 32];
    s_bytes.copy_from_slice(&sig[32..64]);

    let r_affine: jubjub::AffinePoint = Option::from(
        jubjub::AffinePoint::from_bytes_pre_zip216_compatibility(r_bytes),
    )
    .ok_or(ShieldedError::InvalidTransaction(
        "invalid redjubjub signature",
    ))?;
    let r_point = jubjub::ExtendedPoint::from(r_affine);

    let s: jubjub::Scalar = Option::from(jubjub::Scalar::from_bytes(&s_bytes)).ok_or(
        ShieldedError::InvalidTransaction("invalid redjubjub signature"),
    )?;

    let c = redjubjub_h_star(&r_bytes, vk_bytes, msg);
    let basepoint = redjubjub_basepoint(kind);
    let check = (basepoint * s) - r_point - (vk_point * c);
    if bool::from(check.mul_by_cofactor().is_identity()) {
        Ok(())
    } else {
        Err(ShieldedError::InvalidTransaction(
            "invalid redjubjub signature",
        ))
    }
}

fn is_libsodium_1_0_15_small_order_r(r_bytes: &[u8; 32]) -> bool {
    LIBSODIUM_1_0_15_SMALL_ORDER_BLACKLIST
        .iter()
        .any(|entry| entry == r_bytes)
}

fn verify_joinsplit_signature(
    pubkey: &[u8; 32],
    sig: &[u8; 64],
    sighash: &[u8; 32],
) -> Result<(), ShieldedError> {
    // Matches C++ libsodium 1.0.15 `crypto_sign_ed25519_verify_detached` (`main.cpp:1434`):
    // rejects non-canonical S (>= L), blacklisted small-order R encodings
    // (`_crypto_sign_ed25519_small_order(sig)`), and all-zero pubkeys, then checks
    // `[S]B == R + [k]A` against canonical R bytes without rejecting non-zero small-order
    // pubkeys (which `ed25519_dalek::VerifyingKey::verify_strict` would reject).
    let mut r_bytes = [0u8; 32];
    r_bytes.copy_from_slice(&sig[..32]);
    if is_libsodium_1_0_15_small_order_r(&r_bytes) {
        return Err(ShieldedError::InvalidTransaction(
            "invalid joinsplit signature",
        ));
    }
    if pubkey.iter().all(|&b| b == 0) {
        return Err(ShieldedError::InvalidTransaction(
            "invalid joinsplit pubkey",
        ));
    }
    let key = VerifyingKey::from_bytes(pubkey)
        .map_err(|_| ShieldedError::InvalidTransaction("invalid joinsplit pubkey"))?;
    let signature = Signature::from_bytes(sig);
    key.verify(sighash, &signature)
        .map_err(|_| ShieldedError::InvalidTransaction("invalid joinsplit signature"))?;
    Ok(())
}

fn verify_joinsplit_proof(
    joinsplit: &JoinSplit,
    join_split_pub_key: &[u8; 32],
    sprout_vk: &PreparedVerifyingKey<Bls12>,
) -> Result<(), ShieldedError> {
    let h_sig = joinsplit_hsig(
        &hash256_le_bytes(&joinsplit.random_seed),
        &[
            hash256_le_bytes(&joinsplit.nullifiers[0]),
            hash256_le_bytes(&joinsplit.nullifiers[1]),
        ],
        join_split_pub_key,
    );

    let vpub_old = u64::try_from(joinsplit.vpub_old)
        .map_err(|_| ShieldedError::InvalidTransaction("joinsplit vpub_old out of range"))?;
    let vpub_new = u64::try_from(joinsplit.vpub_new)
        .map_err(|_| ShieldedError::InvalidTransaction("joinsplit vpub_new out of range"))?;

    match &joinsplit.proof {
        SproutProof::Groth(proof) => {
            let ok = zcash_proofs::sprout::verify_proof(
                proof,
                &hash256_le_bytes(&joinsplit.anchor),
                &h_sig,
                &hash256_le_bytes(&joinsplit.macs[0]),
                &hash256_le_bytes(&joinsplit.macs[1]),
                &hash256_le_bytes(&joinsplit.nullifiers[0]),
                &hash256_le_bytes(&joinsplit.nullifiers[1]),
                &hash256_le_bytes(&joinsplit.commitments[0]),
                &hash256_le_bytes(&joinsplit.commitments[1]),
                vpub_old,
                vpub_new,
                sprout_vk,
            );
            if !ok {
                return Err(ShieldedError::InvalidTransaction("invalid joinsplit proof"));
            }
            Ok(())
        }
        SproutProof::Phgr(_) => {
            // fluxd skips PHGR verification post-Sapling; accept for parity.
            Ok(())
        }
    }
}

fn joinsplit_hsig(
    random_seed: &[u8; 32],
    nullifiers: &[[u8; 32]; 2],
    join_split_pub_key: &[u8; 32],
) -> [u8; 32] {
    let mut data = Vec::with_capacity(32 + 32 * 2 + 32);
    data.extend_from_slice(random_seed);
    for nf in nullifiers {
        data.extend_from_slice(nf);
    }
    data.extend_from_slice(join_split_pub_key);

    let hash = blake2b_simd::Params::new()
        .hash_length(32)
        .personal(b"ZcashComputehSig")
        .hash(&data);
    let mut out = [0u8; 32];
    out.copy_from_slice(hash.as_bytes());
    out
}

fn verify_sapling_spend(
    spend: &SpendDescription,
    sighash: &[u8; 32],
    spend_vk: &PreparedVerifyingKey<Bls12>,
) -> Result<ValueCommitment, ShieldedError> {
    let cv = parse_value_commitment(&hash256_le_bytes(&spend.cv))?;
    let anchor = parse_anchor(&hash256_le_bytes(&spend.anchor))?;
    let rk_bytes = hash256_le_bytes(&spend.rk);
    let proof = Proof::<Bls12>::read(&spend.zkproof[..])
        .map_err(|_| ShieldedError::InvalidTransaction("invalid sapling spend proof"))?;

    let rk_affine: jubjub::AffinePoint = Option::from(
        jubjub::AffinePoint::from_bytes_pre_zip216_compatibility(rk_bytes),
    )
    .ok_or(ShieldedError::InvalidTransaction(
        "sapling spend auth key invalid",
    ))?;
    if bool::from(rk_affine.is_small_order()) {
        return Err(ShieldedError::InvalidTransaction(
            "sapling spend description invalid",
        ));
    }

    if verify_redjubjub_pre_zip216(
        RedJubjubKind::SpendAuth,
        &rk_bytes,
        &spend.spend_auth_sig,
        sighash,
    )
    .is_err()
    {
        return Err(ShieldedError::InvalidTransaction(
            "sapling spend description invalid",
        ));
    }

    let cv_affine = cv.as_inner().to_affine();
    let nf_bits = multipack::bytes_to_bits_le(&hash256_le_bytes(&spend.nullifier));
    let nf_packed: Vec<bls12_381::Scalar> = multipack::compute_multipacking(&nf_bits);
    if nf_packed.len() != 2 {
        return Err(ShieldedError::InvalidTransaction(
            "sapling spend description invalid",
        ));
    }
    let public_input = [
        rk_affine.get_u(),
        rk_affine.get_v(),
        cv_affine.get_u(),
        cv_affine.get_v(),
        anchor,
        nf_packed[0],
        nf_packed[1],
    ];
    if verify_proof(spend_vk, &proof, &public_input[..]).is_err() {
        return Err(ShieldedError::InvalidTransaction(
            "sapling spend description invalid",
        ));
    }
    Ok(cv)
}

fn verify_sapling_output(
    output: &OutputDescription,
    output_vk: &PreparedVerifyingKey<Bls12>,
) -> Result<ValueCommitment, ShieldedError> {
    let cv = parse_value_commitment(&hash256_le_bytes(&output.cv))?;
    let cmu = parse_cmu(&hash256_le_bytes(&output.cm))?;
    let epk = parse_epk(&hash256_le_bytes(&output.ephemeral_key))?;
    let proof = Proof::<Bls12>::read(&output.zkproof[..])
        .map_err(|_| ShieldedError::InvalidTransaction("invalid sapling output proof"))?;

    if bool::from(epk.is_small_order()) {
        return Err(ShieldedError::InvalidTransaction(
            "sapling output description invalid",
        ));
    }

    let cv_affine = cv.as_inner().to_affine();
    let epk_affine = epk.to_affine();
    let cmu_scalar: bls12_381::Scalar = Option::from(bls12_381::Scalar::from_repr(cmu.to_bytes()))
        .ok_or(ShieldedError::InvalidTransaction(
            "sapling note commitment invalid",
        ))?;
    let public_input = [
        cv_affine.get_u(),
        cv_affine.get_v(),
        epk_affine.get_u(),
        epk_affine.get_v(),
        cmu_scalar,
    ];
    if verify_proof(output_vk, &proof, &public_input[..]).is_err() {
        return Err(ShieldedError::InvalidTransaction(
            "sapling output description invalid",
        ));
    }
    Ok(cv)
}

fn verify_sapling(
    tx: &Transaction,
    sighash: &[u8; 32],
    params: &ShieldedParams,
) -> Result<(), ShieldedError> {
    let mut cv_sum = CommitmentSum::zero();
    let total_proofs = tx.shielded_spends.len() + tx.shielded_outputs.len();

    if total_proofs >= 2 {
        let (spend_res, output_res) = rayon::join(
            || {
                tx.shielded_spends
                    .par_iter()
                    .map(|spend| verify_sapling_spend(spend, sighash, &params.spend_vk))
                    .collect::<Result<Vec<_>, _>>()
            },
            || {
                tx.shielded_outputs
                    .par_iter()
                    .map(|output| verify_sapling_output(output, &params.output_vk))
                    .collect::<Result<Vec<_>, _>>()
            },
        );
        for cv in spend_res? {
            cv_sum += &cv;
        }
        for cv in output_res? {
            cv_sum -= &cv;
        }
    } else {
        for spend in &tx.shielded_spends {
            let cv = verify_sapling_spend(spend, sighash, &params.spend_vk)?;
            cv_sum += &cv;
        }
        for output in &tx.shielded_outputs {
            let cv = verify_sapling_output(output, &params.output_vk)?;
            cv_sum -= &cv;
        }
    }

    if !(tx.shielded_spends.is_empty() && tx.shielded_outputs.is_empty()) {
        let bvk = cv_sum.into_bvk(tx.value_balance);
        let bvk_bytes: [u8; 32] = bvk.into();
        if verify_redjubjub_pre_zip216(RedJubjubKind::Binding, &bvk_bytes, &tx.binding_sig, sighash)
            .is_err()
        {
            return Err(ShieldedError::InvalidTransaction(
                "sapling binding signature invalid",
            ));
        }
    }

    Ok(())
}

fn parse_value_commitment(bytes: &[u8; 32]) -> Result<ValueCommitment, ShieldedError> {
    Option::from(ValueCommitment::from_bytes_not_small_order(bytes)).ok_or(
        ShieldedError::InvalidTransaction("sapling value commitment invalid"),
    )
}

fn parse_anchor(bytes: &[u8; 32]) -> Result<bls12_381::Scalar, ShieldedError> {
    Option::from(jubjub::Base::from_repr(*bytes))
        .ok_or(ShieldedError::InvalidTransaction("sapling anchor invalid"))
}

fn parse_cmu(bytes: &[u8; 32]) -> Result<ExtractedNoteCommitment, ShieldedError> {
    Option::from(ExtractedNoteCommitment::from_bytes(bytes)).ok_or(
        ShieldedError::InvalidTransaction("sapling note commitment invalid"),
    )
}

fn canonicalize_pre_zip216_jubjub(bytes: &[u8; 32]) -> [u8; 32] {
    // C++ fluxd links pre-ZIP-216 librustzcash (`06da3b9a`), which ignores the
    // sign bit when `u == 0` (the two points `(0, +1)` and `(0, -1)`).
    if (bytes[31] & 0x80) == 0 {
        return *bytes;
    }
    let mut cleared = *bytes;
    cleared[31] &= 0x7f;
    let one = jubjub::Base::ONE.to_repr();
    let neg_one = (-jubjub::Base::ONE).to_repr();
    if cleared == one || cleared == neg_one {
        cleared
    } else {
        *bytes
    }
}

fn parse_epk(bytes: &[u8; 32]) -> Result<jubjub::ExtendedPoint, ShieldedError> {
    let canonical = canonicalize_pre_zip216_jubjub(bytes);
    Option::from(jubjub::ExtendedPoint::from_bytes(&canonical))
        .ok_or(ShieldedError::InvalidTransaction("sapling epk invalid"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};

    #[test]
    fn joinsplit_ed25519_matches_libsodium_1_0_15() {
        let sighash = [0x42u8; 32];

        // Standard signature passes.
        let sk = SigningKey::from_bytes(&[0x11; 32]);
        let pk = sk.verifying_key().to_bytes();
        let sig = sk.sign(&sighash).to_bytes();
        assert!(verify_joinsplit_signature(&pk, &sig, &sighash).is_ok());

        // All-zero pubkey MUST be rejected (libsodium `_crypto_sign_ed25519_is_zero`).
        let zero_pk = [0u8; 32];
        assert!(verify_joinsplit_signature(&zero_pk, &[0u8; 64], &sighash).is_err());

        // Small-order identity pubkey (0, 1) = [1, 0, ..., 0] with R = identity, S = 0:
        // libsodium 1.0.15 rejects R in `_crypto_sign_ed25519_small_order(sig)`,
        // even though plain `ed25519_dalek::VerifyingKey::verify` accepts it.
        let mut identity_pk = [0u8; 32];
        identity_pk[0] = 1;
        let mut small_order_sig = [0u8; 64];
        small_order_sig[0] = 1; // R = identity, S = 0
        let identity_vk = VerifyingKey::from_bytes(&identity_pk).expect("identity vk");
        assert!(identity_vk
            .verify(&sighash, &Signature::from_bytes(&small_order_sig))
            .is_ok());
        assert!(verify_joinsplit_signature(&identity_pk, &small_order_sig, &sighash).is_err());

        // Every single libsodium 1.0.15 blacklisted R encoding MUST be rejected.
        for (idx, blacklisted_r) in LIBSODIUM_1_0_15_SMALL_ORDER_BLACKLIST.iter().enumerate() {
            assert!(
                is_libsodium_1_0_15_small_order_r(blacklisted_r),
                "blacklist helper missed entry {idx}"
            );
            let mut bad_sig = [0u8; 64];
            bad_sig[..32].copy_from_slice(blacklisted_r);
            assert!(
                verify_joinsplit_signature(&identity_pk, &bad_sig, &sighash).is_err(),
                "expected blacklist entry {idx} to be rejected for identity_pk"
            );
            assert!(
                verify_joinsplit_signature(&pk, &bad_sig, &sighash).is_err(),
                "expected blacklist entry {idx} to be rejected for standard pk"
            );
        }
    }

    #[test]
    fn redjubjub_pre_zip216_accepts_canonical_and_non_canonical_r_and_rejects_invalid() {
        let mut rng = ChaCha20Rng::from_seed([0x5au8; 32]);
        let msg = [0x33u8; 32];

        // 1. Canonical SpendAuth and Binding signatures from redjubjub pass.
        let spend_sk = redjubjub::SigningKey::<redjubjub::SpendAuth>::new(&mut rng);
        let spend_vk = redjubjub::VerificationKey::from(&spend_sk);
        let spend_vk_bytes: [u8; 32] = spend_vk.into();
        let spend_sig: [u8; 64] = spend_sk.sign(&mut rng, &msg).into();
        assert!(verify_redjubjub_pre_zip216(
            RedJubjubKind::SpendAuth,
            &spend_vk_bytes,
            &spend_sig,
            &msg,
        )
        .is_ok());
        // Cross-generator mismatch must fail.
        assert!(verify_redjubjub_pre_zip216(
            RedJubjubKind::Binding,
            &spend_vk_bytes,
            &spend_sig,
            &msg,
        )
        .is_err());

        let bind_sk = redjubjub::SigningKey::<redjubjub::Binding>::new(&mut rng);
        let bind_vk = redjubjub::VerificationKey::from(&bind_sk);
        let bind_vk_bytes: [u8; 32] = bind_vk.into();
        let bind_sig: [u8; 64] = bind_sk.sign(&mut rng, &msg).into();
        assert!(verify_redjubjub_pre_zip216(
            RedJubjubKind::Binding,
            &bind_vk_bytes,
            &bind_sig,
            &msg,
        )
        .is_ok());

        // 2. Non-canonical pre-ZIP-216 R encodings (`(0, +1)` = `01 00..00 80` and
        //    `(0, -1)` with top bit set) with nonce 0 (`S = c * sk`) MUST pass for
        //    both SpendAuth and Binding, while strict ZIP-216 `redjubjub` rejects them.
        let sk_scalar = jubjub::Scalar::from(0x1234_5678_9abc_def1u64);
        let mut non_canon_identity_r = [0u8; 32];
        non_canon_identity_r[0] = 1;
        non_canon_identity_r[31] = 0x80;
        let mut non_canon_neg_one_r = (-jubjub::Base::ONE).to_repr();
        non_canon_neg_one_r[31] |= 0x80;

        for (kind, strict_check) in [
            (RedJubjubKind::SpendAuth, true),
            (RedJubjubKind::Binding, false),
        ] {
            let vk_point = redjubjub_basepoint(kind) * sk_scalar;
            let vk_bytes = vk_point.to_bytes();

            for r_bytes in [non_canon_identity_r, non_canon_neg_one_r] {
                let c = redjubjub_h_star(&r_bytes, &vk_bytes, &msg);
                let s = c * sk_scalar;
                let mut sig = [0u8; 64];
                sig[..32].copy_from_slice(&r_bytes);
                sig[32..64].copy_from_slice(&s.to_bytes());

                // Pre-ZIP-216 verifier accepts.
                assert!(
                    verify_redjubjub_pre_zip216(kind, &vk_bytes, &sig, &msg).is_ok(),
                    "pre-ZIP-216 non-canonical R must pass for {kind:?}"
                );

                // Strict ZIP-216 redjubjub verifier rejects (confirming why local helper is needed).
                if strict_check {
                    let vk = redjubjub::VerificationKey::<redjubjub::SpendAuth>::try_from(vk_bytes)
                        .expect("canonical vk");
                    assert!(vk.verify(&msg, &redjubjub::Signature::from(sig)).is_err());
                } else {
                    let vk = redjubjub::VerificationKey::<redjubjub::Binding>::try_from(vk_bytes)
                        .expect("canonical vk");
                    assert!(vk.verify(&msg, &redjubjub::Signature::from(sig)).is_err());
                }
            }
        }

        // 3. Non-canonical S >= L (exact modulus L and all-0xff) MUST fail.
        // Jubjub Fr modulus L = 0x0e7db4ea6533afa906673b0101343b00a6682093ccc81082d0970e5ed6f72cb7
        let jubjub_l_le: [u8; 32] = [
            0xb7, 0x2c, 0xf7, 0xd6, 0x5e, 0x0e, 0x97, 0xd0, 0x82, 0x10, 0xc8, 0xcc, 0x93, 0x20,
            0x68, 0xa6, 0x00, 0x3b, 0x34, 0x01, 0x01, 0x3b, 0x67, 0x06, 0xa9, 0xaf, 0x33, 0x65,
            0xea, 0xb4, 0x7d, 0x0e,
        ];
        let mut bad_s_modulus = spend_sig;
        bad_s_modulus[32..64].copy_from_slice(&jubjub_l_le);
        assert!(verify_redjubjub_pre_zip216(
            RedJubjubKind::SpendAuth,
            &spend_vk_bytes,
            &bad_s_modulus,
            &msg,
        )
        .is_err());

        let mut bad_s_max = bind_sig;
        bad_s_max[32..64].fill(0xff);
        assert!(verify_redjubjub_pre_zip216(
            RedJubjubKind::Binding,
            &bind_vk_bytes,
            &bad_s_max,
            &msg,
        )
        .is_err());

        // 4. Corrupted signature or message MUST fail.
        let mut corrupted_sig = spend_sig;
        corrupted_sig[63] ^= 0x01;
        assert!(verify_redjubjub_pre_zip216(
            RedJubjubKind::SpendAuth,
            &spend_vk_bytes,
            &corrupted_sig,
            &msg,
        )
        .is_err());

        let mut wrong_msg = msg;
        wrong_msg[0] ^= 0x01;
        assert!(verify_redjubjub_pre_zip216(
            RedJubjubKind::SpendAuth,
            &spend_vk_bytes,
            &spend_sig,
            &wrong_msg,
        )
        .is_err());
    }

    #[test]
    fn sapling_epk_accepts_pre_zip216_non_canonical_u_zero_encodings() {
        let mut non_canon_pos_one = jubjub::Base::ONE.to_repr();
        non_canon_pos_one[31] |= 0x80;
        let p_pos = parse_epk(&non_canon_pos_one).expect("pre-ZIP-216 (0, +1)");
        assert_eq!(p_pos, jubjub::ExtendedPoint::identity());

        let mut non_canon_neg_one = (-jubjub::Base::ONE).to_repr();
        non_canon_neg_one[31] |= 0x80;
        let p_neg = parse_epk(&non_canon_neg_one).expect("pre-ZIP-216 (0, -1)");
        let expected_neg =
            jubjub::ExtendedPoint::from_bytes(&(-jubjub::Base::ONE).to_repr()).unwrap();
        assert_eq!(p_neg, expected_neg);
    }
}
