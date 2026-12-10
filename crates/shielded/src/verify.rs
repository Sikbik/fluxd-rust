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

fn verify_joinsplit_signature(
    pubkey: &[u8; 32],
    sig: &[u8; 64],
    sighash: &[u8; 32],
) -> Result<(), ShieldedError> {
    // Matches C++ libsodium 1.0.15 `crypto_sign_ed25519_verify_detached` (`main.cpp:1434`):
    // rejects all-zero pubkeys and non-canonical S (>= L), checks `[S]B == R + [k]A`
    // against canonical R bytes, and does NOT reject non-zero small-order keys/R
    // (which `ed25519_dalek::VerifyingKey::verify_strict` would reject).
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
    let rk = parse_rk(&hash256_le_bytes(&spend.rk))?;
    let spend_auth_sig = redjubjub::Signature::from(spend.spend_auth_sig);
    let proof = Proof::<Bls12>::read(&spend.zkproof[..])
        .map_err(|_| ShieldedError::InvalidTransaction("invalid sapling spend proof"))?;

    let rk_affine: jubjub::AffinePoint = Option::from(jubjub::AffinePoint::from_bytes(rk.into()))
        .ok_or(ShieldedError::InvalidTransaction(
        "sapling spend auth key invalid",
    ))?;
    if bool::from(rk_affine.is_small_order()) {
        return Err(ShieldedError::InvalidTransaction(
            "sapling spend description invalid",
        ));
    }

    if rk.verify(sighash, &spend_auth_sig).is_err() {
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
        let binding_sig = redjubjub::Signature::from(tx.binding_sig);
        let bvk = cv_sum.into_bvk(tx.value_balance);
        if bvk.verify(sighash, &binding_sig).is_err() {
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

fn parse_rk(
    bytes: &[u8; 32],
) -> Result<redjubjub::VerificationKey<redjubjub::SpendAuth>, ShieldedError> {
    redjubjub::VerificationKey::try_from(*bytes)
        .map_err(|_| ShieldedError::InvalidTransaction("sapling spend auth key invalid"))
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

        // Small-order identity pubkey (1, 0) = [1, 0, ..., 0] with R = identity, S = 0:
        // [0]B - [k]Identity = Identity == R, so libsodium 1.0.15 accepts it while
        // `verify_strict` would reject it.
        let mut identity_pk = [0u8; 32];
        identity_pk[0] = 1;
        let mut small_order_sig = [0u8; 64];
        small_order_sig[0] = 1; // R = identity, S = 0
        assert!(verify_joinsplit_signature(&identity_pk, &small_order_sig, &sighash).is_ok());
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
