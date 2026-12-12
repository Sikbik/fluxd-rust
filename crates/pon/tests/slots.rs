use fluxd_consensus::params::{consensus_params, hash256_from_hex, Network};
use fluxd_pon::slot::{get_slot_number, pon_hash};
use fluxd_pon::validation::{check_proof_of_node, PonError};
use fluxd_pow::difficulty::compact_to_target;
use fluxd_primitives::OutPoint;

#[test]
fn cpp_pon_hash_at_adjacent_slot_boundaries() {
    // PONTest.PONHashCalculation, SHA256d over the 72-byte CHashWriter input.
    let collateral = OutPoint {
        hash: hash256_from_hex(&"1234567890abcdef".repeat(4)).unwrap(),
        index: 1,
    };
    let prev = hash256_from_hex(&"fedcba0987654321".repeat(4)).unwrap();
    let params = consensus_params(Network::Mainnet);
    for (slot, expected) in [
        (
            12_345,
            "76e69d3f0102d0bda77b2de3ecb7f80f8f57b780f0a95f93f1d714479125d02a",
        ),
        (
            12_346,
            "72a89555bd8880c1f99c0d43133d1b96ded043c14bf8ad9dbbb7461ff8b50269",
        ),
    ] {
        let first = 1_516_980_000 + i64::from(slot) * 30;
        for timestamp in [first, first + 29] {
            let actual = get_slot_number(timestamp, params.genesis_time, &params);
            assert_eq!(actual, slot);
            assert_eq!(
                pon_hash(&collateral, &prev, actual),
                hash256_from_hex(expected).unwrap()
            );
        }
    }
}

#[test]
fn target_limit_switches_on_the_first_height_after_the_initial_window() {
    // CheckProofOfNode raises the limit on mainnet and lowers it on testnet.
    for (network, height, limit, next_larger) in [
        (Network::Mainnet, 2_020_029, 0x1f0b_ffff, 0x1f0c_0000),
        (Network::Mainnet, 2_020_030, 0x200f_ffff, 0x2010_0000),
        (Network::Testnet, 859, 0x207f_ffff, 0x2100_8000),
        (Network::Testnet, 860, 0x200f_ffff, 0x2010_0000),
    ] {
        let params = consensus_params(network);
        let mut hash = compact_to_target(limit).unwrap();
        check_proof_of_node(&hash, limit, height, &params).unwrap();
        hash[0] += 1;
        assert!(matches!(
            check_proof_of_node(&hash, limit, height, &params),
            Err(PonError::InvalidHeader("pon hash does not meet target"))
        ));
        assert!(matches!(
            check_proof_of_node(&[0; 32], next_larger, height, &params),
            Err(PonError::InvalidHeader("pon target above limit"))
        ));
    }
}
