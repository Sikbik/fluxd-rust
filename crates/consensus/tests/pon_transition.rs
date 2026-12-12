use fluxd_consensus::{consensus_params, constants::max_reorg_depth, Network};

#[test]
fn mainnet_deep_reorg_window_includes_both_endpoints_but_pon_continues() {
    let params = consensus_params(Network::Mainnet);
    for (height, pon, depth) in [
        (2_019_999, false, 40),
        (2_020_000, true, 5_000),
        (2_025_000, true, 5_000),
        (2_025_001, true, 40),
    ] {
        assert_eq!(params.pon_blocks_active(height), pon, "height {height}");
        assert_eq!(max_reorg_depth(i64::from(height)), depth, "height {height}");
    }
}
