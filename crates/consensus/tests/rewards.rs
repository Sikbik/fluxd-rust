use fluxd_consensus::{
    block_subsidy, consensus_params, fluxnode_subsidy, min_dev_fund_amount, Network,
};

#[test]
fn mainnet_slow_start_and_halvings_match_get_block_subsidy() {
    let params = consensus_params(Network::Mainnet);
    // C++ GetBlockSubsidy skips the middle payout of the 5,000-block ramp.
    for (height, expected) in [
        (1, 1_302_000_000_000_000),
        (2, 6_000_000),
        (2_499, 7_497_000_000),
        (2_500, 7_503_000_000),
        (4_999, 15_000_000_000),
        (5_000, 15_000_000_000),
        (657_849, 15_000_000_000),
        (657_850, 7_500_000_000),
        (1_313_199, 7_500_000_000),
        (1_313_200, 3_750_000_000),
    ] {
        assert_eq!(block_subsidy(height, &params), expected, "height {height}");
    }
}

#[test]
fn pon_reductions_stop_at_each_networks_cap() {
    // Opt-in PoN regtest starts at height 1 but counts reductions from -1.
    let reduction_20 = (189_119_237, 170_207_313);
    let reduction_10 = (542_388_684, 488_149_815);
    for (network, last, interval, (before, capped)) in [
        (Network::Mainnet, 23_044_000, 1_051_200, reduction_20),
        (Network::Testnet, 10_512_800, 525_600, reduction_20),
        (Network::Regtest, 999, 100, reduction_10),
    ] {
        let mut params = consensus_params(network);
        if network == Network::Regtest {
            params.regtest_pon = true;
        }
        let subsidies =
            [last - 1, last, last + interval].map(|height| block_subsidy(height, &params));
        assert_eq!(subsidies, [before, capped, capped], "{network:?}");
    }
}

#[test]
fn pon_tier_rounding_remainders_go_to_the_development_fund() {
    let params = consensus_params(Network::Mainnet);
    // GetMinDevFundAmount leaves the remainder after three integer payouts.
    // At year ten this is three zatoshis more than floor(total / 28).
    for (year, total, tiers, fund) in [
        (
            8,
            602_654_094,
            [43_046_721, 150_663_523, 387_420_489],
            21_523_361,
        ),
        (
            10,
            488_149_815,
            [34_867_843, 122_037_453, 313_810_595],
            17_433_924,
        ),
        (
            20,
            170_207_313,
            [12_157_665, 42_551_828, 109_418_986],
            6_078_834,
        ),
    ] {
        let height = 2_020_000 + year * 1_051_200;
        assert_eq!(block_subsidy(height, &params), total);
        let payouts = [1, 2, 3].map(|tier| fluxnode_subsidy(height, total, tier, &params));
        assert_eq!(payouts, tiers, "year {year}");
        assert_eq!(min_dev_fund_amount(height, &params), fund, "year {year}");
        assert_eq!(payouts.iter().sum::<i64>() + fund, total);
    }
}
