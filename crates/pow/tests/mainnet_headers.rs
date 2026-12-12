//! Complete public mainnet headers from either side of both Equihash upgrades.
//! Each row contains height, display hash, and the full wire header.
use fluxd_consensus::params::{hash256_from_hex, Network};
use fluxd_pow::difficulty::block_proof;
use fluxd_pow::validation::{
    validate_pow_header, validate_pow_header_with_solution, CheckedSolution,
};
use fluxd_primitives::block::BlockHeader;

fn vectors() -> impl Iterator<Item = (i32, BlockHeader)> {
    include_str!("vectors/mainnet_headers.txt")
        .lines()
        .map(|row| {
            let mut fields = row.split_whitespace();
            let height = fields.next().unwrap().parse::<i32>().unwrap();
            let hash = fields.next().unwrap();
            let hex = fields.next().unwrap();
            let bytes: Vec<_> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            let header = BlockHeader::consensus_decode(&bytes).unwrap();
            assert_eq!(header.hash(), hash256_from_hex(hash).unwrap());
            (height, header)
        })
}

#[test]
fn mainnet_headers_contribute_exact_chain_work() {
    // GetBlockProof for each header, computed as floor(2^256 / (target + 1)).
    let expected = [
        (1, 8_192u64),
        (125_099, 209_281_610),
        (125_100, 217_041_615),
        (125_111, 8_192),
        (372_499, 45_172_271),
        (372_500, 45_305_363),
        (372_511, 14_801_658),
        (2_019_999, 91_624_209),
    ];
    let actual: Vec<_> = vectors()
        .map(|(height, header)| (height, block_proof(header.bits).unwrap()))
        .collect();
    assert_eq!(actual, expected.map(|(height, work)| (height, work.into())));
}

#[test]
fn parallel_and_serial_checks_agree_across_epochs() {
    let params = fluxd_consensus::consensus_params(Network::Mainnet);
    let mut count = 0;
    for (height, header) in vectors() {
        validate_pow_header(&header, height, &params).unwrap();
        let proof = CheckedSolution::verify(&header, height, &params).unwrap();
        validate_pow_header_with_solution(&header, height, &params, Some(&proof)).unwrap();

        let wrong_epoch = if header.solution.len() == 1344 {
            372_511
        } else {
            1
        };
        assert!(
            validate_pow_header_with_solution(&header, wrong_epoch, &params, Some(&proof)).is_err()
        );
        let mut alternate = params.clone();
        alternate.pow_limit = [0; 32];
        assert!(
            validate_pow_header_with_solution(&header, height, &alternate, Some(&proof)).is_err()
        );
        let mut changed = header.clone();
        changed.solution[0] ^= 1;
        assert!(
            validate_pow_header_with_solution(&changed, height, &params, Some(&proof)).is_err()
        );
        assert!(CheckedSolution::verify(&changed, height, &params).is_err());
        count += 1;
    }
    assert_eq!(count, 8);
}
