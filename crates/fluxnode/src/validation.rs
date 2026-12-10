//! Fluxnode schedule helpers derived from chain parameters.

use fluxd_consensus::{ChainParams, FluxnodeParams, TimedPublicKey};
use fluxd_primitives::transaction::{
    has_flux_tx_delegates_feature, is_canonical_cpubkey, is_flux_tx_normal_type,
    is_flux_tx_p2sh_type, FluxnodeDelegates, FluxnodeStartVariantV6, FluxnodeTx, FluxnodeTxV5,
    FluxnodeTxV6, FLUXNODE_TX_TYPE_P2SH_BIT,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FluxnodeTier {
    Cumulus,
    Nimbus,
    Stratus,
}

pub fn start_payments_height(params: &ChainParams) -> i64 {
    params.fluxnode.start_payments_height
}

pub fn enforced_tiers(height: i64, params: &ChainParams) -> Vec<FluxnodeTier> {
    let mut tiers = Vec::new();
    if height >= params.fluxnode.cumulus_transition_end {
        tiers.push(FluxnodeTier::Cumulus);
    }
    if height >= params.fluxnode.nimbus_transition_end {
        tiers.push(FluxnodeTier::Nimbus);
    }
    if height >= params.fluxnode.stratus_transition_end {
        tiers.push(FluxnodeTier::Stratus);
    }
    tiers
}

pub fn should_enforce_new_collateral(height: i64, params: &ChainParams) -> bool {
    height >= params.fluxnode.cumulus_transition_start
        && height < params.fluxnode.stratus_transition_end + 10
}

pub fn benchmarking_key_at(time: u32, params: &ChainParams) -> TimedPublicKey {
    select_active_key(
        time,
        params.fluxnode.benchmarking_public_keys,
        "benchmarking",
    )
}

pub fn p2sh_keys_at(time: u32, params: &ChainParams) -> Vec<TimedPublicKey> {
    params
        .fluxnode
        .p2sh_public_keys
        .iter()
        .copied()
        .filter(|key| key.valid_from <= time)
        .collect()
}

fn select_active_key(time: u32, keys: &[TimedPublicKey], label: &'static str) -> TimedPublicKey {
    keys.iter()
        .rev()
        .find(|key| time >= key.valid_from)
        .or_else(|| keys.first())
        .copied()
        .unwrap_or_else(|| panic!("missing {label} public keys"))
}

pub fn fluxnode_params(params: &ChainParams) -> &FluxnodeParams {
    &params.fluxnode
}

pub fn validate_fluxnode_tx(tx: &FluxnodeTx, version: i32) -> Result<(), &'static str> {
    match tx {
        FluxnodeTx::V5(payload) => validate_fluxnode_v5(payload, version),
        FluxnodeTx::V6(payload) => validate_fluxnode_v6(payload, version),
    }
}

fn validate_fluxnode_v5(tx: &FluxnodeTxV5, version: i32) -> Result<(), &'static str> {
    if version != 5 {
        return Err("fluxnode v5 payload used with non-v5 transaction");
    }
    match tx {
        FluxnodeTxV5::Start(start) => {
            if !is_canonical_cpubkey(&start.collateral_pubkey) {
                return Err("fluxnode v5 start has non-canonical collateral pubkey");
            }
            if !is_canonical_cpubkey(&start.pubkey) {
                return Err("fluxnode v5 start has non-canonical pubkey");
            }
        }
        FluxnodeTxV5::Confirm(_) => {}
    }
    Ok(())
}

fn validate_fluxnode_v6(tx: &FluxnodeTxV6, version: i32) -> Result<(), &'static str> {
    if version != 6 {
        return Err("fluxnode v6 payload used with non-v6 transaction");
    }
    match tx {
        FluxnodeTxV6::Start(start) => {
            let flux_version = start.flux_tx_version;
            let is_normal = is_flux_tx_normal_type(flux_version, true)
                && (flux_version & FLUXNODE_TX_TYPE_P2SH_BIT) == 0;
            let is_p2sh = is_flux_tx_p2sh_type(flux_version, true);
            if !(is_normal || is_p2sh) {
                return Err("fluxnode v6 start has invalid version bits");
            }
            match &start.variant {
                FluxnodeStartVariantV6::Normal {
                    collateral_pubkey,
                    pubkey,
                    ..
                } => {
                    if !is_canonical_cpubkey(collateral_pubkey) {
                        return Err("fluxnode v6 start has non-canonical collateral pubkey");
                    }
                    if !is_canonical_cpubkey(pubkey) {
                        return Err("fluxnode v6 start has non-canonical pubkey");
                    }
                }
                FluxnodeStartVariantV6::P2sh { pubkey, .. } => {
                    if !is_canonical_cpubkey(pubkey) {
                        return Err("fluxnode v6 start has non-canonical pubkey");
                    }
                }
            }
            if has_flux_tx_delegates_feature(flux_version) {
                if !start.using_delegates {
                    return Err("fluxnode v6 delegates feature set without flag");
                }
                let delegates = start
                    .delegates
                    .as_ref()
                    .ok_or("fluxnode v6 delegates flag set without payload")?;
                if delegates.kind != FluxnodeDelegates::UPDATE
                    && delegates.kind != FluxnodeDelegates::SIGNING
                {
                    return Err("fluxnode v6 delegates has invalid type");
                }
                if delegates.delegate_starting_keys.len() > FluxnodeDelegates::MAX_PUBKEYS_LENGTH {
                    return Err("fluxnode v6 delegates has too many keys");
                }
                for pubkey in &delegates.delegate_starting_keys {
                    // Matches C++ CFluxnodeDelegates::IsValid() (`transaction.h:144`):
                    // `CPubKey::IsValid() && CPubKey::IsCompressed()` checks syntactic
                    // 33-byte 0x02/0x03 encoding, NOT full secp256k1 curve membership.
                    if pubkey.len() != 33 || !matches!(pubkey[0], 0x02 | 0x03) {
                        return Err("fluxnode v6 delegate pubkey must be compressed");
                    }
                }
            } else if start.using_delegates || start.delegates.is_some() {
                return Err("fluxnode v6 delegates present without feature");
            }
        }
        FluxnodeTxV6::Confirm(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_primitives::outpoint::OutPoint;
    use fluxd_primitives::transaction::{
        FluxnodeStartV5, FluxnodeStartV6, FluxnodeStartVariantV6,
        FLUXNODE_TX_FEATURE_DELEGATES_BIT, FLUXNODE_TX_TYPE_NORMAL_BIT,
    };

    #[test]
    fn v6_delegates_check_is_syntactic_like_cpp_cpubkey_is_valid() {
        // 0x02 followed by all 0xff bytes is NOT a valid point on secp256k1,
        // but C++ `CPubKey::IsValid() && CPubKey::IsCompressed()` accepts it.
        let mut off_curve = vec![0x02u8; 33];
        for b in &mut off_curve[1..] {
            *b = 0xff;
        }
        let tx = FluxnodeTx::V6(FluxnodeTxV6::Start(FluxnodeStartV6 {
            flux_tx_version: FLUXNODE_TX_TYPE_NORMAL_BIT | FLUXNODE_TX_FEATURE_DELEGATES_BIT,
            variant: FluxnodeStartVariantV6::Normal {
                collateral: OutPoint::null(),
                collateral_pubkey: vec![0x02; 33],
                pubkey: vec![0x03; 33],
                sig_time: 100,
                sig: Vec::new(),
            },
            using_delegates: true,
            delegates: Some(FluxnodeDelegates {
                version: FluxnodeDelegates::INITIAL_VERSION,
                kind: FluxnodeDelegates::UPDATE,
                delegate_starting_keys: vec![off_curve],
            }),
        }));
        assert!(validate_fluxnode_tx(&tx, 6).is_ok());

        // Header byte 0x04 with len 33 or uncompressed 65 bytes must be rejected.
        let bad_tx = FluxnodeTx::V6(FluxnodeTxV6::Start(FluxnodeStartV6 {
            flux_tx_version: FLUXNODE_TX_TYPE_NORMAL_BIT | FLUXNODE_TX_FEATURE_DELEGATES_BIT,
            variant: FluxnodeStartVariantV6::Normal {
                collateral: OutPoint::null(),
                collateral_pubkey: vec![0x02; 33],
                pubkey: vec![0x03; 33],
                sig_time: 100,
                sig: Vec::new(),
            },
            using_delegates: true,
            delegates: Some(FluxnodeDelegates {
                version: FluxnodeDelegates::INITIAL_VERSION,
                kind: FluxnodeDelegates::UPDATE,
                delegate_starting_keys: vec![vec![0x04; 33]],
            }),
        }));
        assert!(validate_fluxnode_tx(&bad_tx, 6).is_err());
    }

    #[test]
    fn v5_start_allows_empty_operator_pubkey_like_cpp_checktransaction() {
        let tx = FluxnodeTx::V5(FluxnodeTxV5::Start(FluxnodeStartV5 {
            collateral: OutPoint::null(),
            collateral_pubkey: vec![0x02; 33],
            pubkey: Vec::new(),
            sig_time: 100,
            sig: Vec::new(),
        }));
        assert!(validate_fluxnode_tx(&tx, 5).is_ok());
    }

    #[test]
    fn start_rejects_non_canonical_cpubkey_encodings() {
        let malformed_keys = [
            vec![0x02u8; 66], // > 65 bytes
            vec![0x05u8; 33], // invalid prefix byte
            vec![0x04u8; 33], // uncompressed prefix with compressed length
            vec![0x02u8; 65], // compressed prefix with uncompressed length
        ];

        for bad_key in &malformed_keys {
            let v5_bad_op = FluxnodeTx::V5(FluxnodeTxV5::Start(FluxnodeStartV5 {
                collateral: OutPoint::null(),
                collateral_pubkey: vec![0x02; 33],
                pubkey: bad_key.clone(),
                sig_time: 100,
                sig: Vec::new(),
            }));
            assert!(validate_fluxnode_tx(&v5_bad_op, 5).is_err());

            let v5_bad_col = FluxnodeTx::V5(FluxnodeTxV5::Start(FluxnodeStartV5 {
                collateral: OutPoint::null(),
                collateral_pubkey: bad_key.clone(),
                pubkey: vec![0x03; 33],
                sig_time: 100,
                sig: Vec::new(),
            }));
            assert!(validate_fluxnode_tx(&v5_bad_col, 5).is_err());

            let v6_bad_normal = FluxnodeTx::V6(FluxnodeTxV6::Start(FluxnodeStartV6 {
                flux_tx_version: FLUXNODE_TX_TYPE_NORMAL_BIT,
                variant: FluxnodeStartVariantV6::Normal {
                    collateral: OutPoint::null(),
                    collateral_pubkey: vec![0x02; 33],
                    pubkey: bad_key.clone(),
                    sig_time: 100,
                    sig: Vec::new(),
                },
                using_delegates: false,
                delegates: None,
            }));
            assert!(validate_fluxnode_tx(&v6_bad_normal, 6).is_err());

            let v6_bad_p2sh = FluxnodeTx::V6(FluxnodeTxV6::Start(FluxnodeStartV6 {
                flux_tx_version: FLUXNODE_TX_TYPE_P2SH_BIT,
                variant: FluxnodeStartVariantV6::P2sh {
                    collateral: OutPoint::null(),
                    pubkey: bad_key.clone(),
                    redeem_script: vec![0x51],
                    sig_time: 100,
                    sig: Vec::new(),
                },
                using_delegates: false,
                delegates: None,
            }));
            assert!(validate_fluxnode_tx(&v6_bad_p2sh, 6).is_err());
        }

        // Valid 65-byte uncompressed keys (0x04/0x06/0x07) and 33-byte compressed keys pass.
        for valid_key in [
            vec![0x02; 33],
            vec![0x03; 33],
            vec![0x04; 65],
            vec![0x06; 65],
            vec![0x07; 65],
        ] {
            let v5_ok = FluxnodeTx::V5(FluxnodeTxV5::Start(FluxnodeStartV5 {
                collateral: OutPoint::null(),
                collateral_pubkey: valid_key.clone(),
                pubkey: valid_key,
                sig_time: 100,
                sig: Vec::new(),
            }));
            assert!(validate_fluxnode_tx(&v5_ok, 5).is_ok());
        }
    }
}
