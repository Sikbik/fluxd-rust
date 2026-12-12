use fluxd_consensus::{consensus_params, Network};
use fluxd_pow::difficulty::{
    compact_to_target, get_next_work_required, hash_meets_target, target_to_compact, HeaderInfo,
};

#[test]
fn every_single_bit_target_round_trips_including_sign_byte_boundaries() {
    for bit in 0..256 {
        let mut target = [0; 32];
        target[bit / 8] = 1 << (bit % 8);
        let bits = target_to_compact(&target);
        assert_eq!(bits & 0x0080_0000, 0);
        assert_eq!(compact_to_target(bits).unwrap(), target, "bit {bit}");
    }
}

#[test]
fn mainnet_retarget_uses_the_candidate_height_at_both_lwma_forks() {
    let params = consensus_params(Network::Mainnet);
    // At half the target spacing, C++ pow.cpp gives 7/8 after Digishield
    // dampening, 1/2 with LWMA and the 67% floor with LWMA3. Divide first.
    for (next, expected) in [
        (124_999, 0x1d00_dfff),
        (125_000, 0x1c7f_ff7f),
        (249_999, 0x1c7f_ff7f),
        (250_000, 0x1d00_ab84),
    ] {
        let chain: Vec<_> = (next - 61..next)
            .map(|height| HeaderInfo {
                height,
                time: 1_516_980_000 + 60 * height,
                bits: 0x1d00_ffff,
            })
            .collect();
        assert_eq!(
            get_next_work_required(&chain, None, &params).unwrap(),
            expected,
            "height {next}"
        );
    }
}

#[test]
fn compact_to_target_roundtrip() {
    let bits = 0x1d00ffff;
    let target = compact_to_target(bits).expect("target");
    let back = target_to_compact(&target);
    assert_eq!(back, bits);
}

#[test]
fn compact_target_layout() {
    let bits = 0x207fffff;
    let target = compact_to_target(bits).expect("target");
    assert!(target[..29].iter().all(|b| *b == 0));
    assert_eq!(target[29], 0xff);
    assert_eq!(target[30], 0xff);
    assert_eq!(target[31], 0x7f);
}

#[test]
fn hash_meets_target_cmp() {
    let target = [0x10u8; 32];
    let smaller = [0x00u8; 32];
    let larger = [0xffu8; 32];
    assert!(hash_meets_target(&smaller, &target));
    assert!(!hash_meets_target(&larger, &target));
}
