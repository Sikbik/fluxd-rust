//! Opt-in parity with the PoN schedule of the C++ v9.1.0 regtest miner.

use fluxd_consensus::params::{chain_params, ChainParams, Network};
use std::path::Path;

pub(super) fn params(network: Network, pon: bool) -> Result<ChainParams, String> {
    let mut params = chain_params(network);
    if pon {
        if network != Network::Regtest {
            return Err("--regtest-pon requires --regtest".into());
        }
        params.consensus.regtest_pon = true;
    }
    Ok(params)
}

// Check under the directory lock before opening, repairing or rebuilding a database.
// The two modes share a genesis hash, so checking genesis alone is insufficient.
pub(super) fn check_directory(dir: &Path, pon: bool) -> Result<(), String> {
    let marker = dir.join("regtest-pon-v1");
    let exists = |path: &Path| path.try_exists().map_err(|e| e.to_string());
    if exists(&marker)? {
        if !pon {
            return Err("this directory requires --regtest --regtest-pon".into());
        }
    } else if pon {
        if exists(&dir.join("db"))? || exists(&dir.join("blocks"))? {
            return Err("--regtest-pon requires a fresh regtest data directory".into());
        }
        crate::write_file_atomic(&marker, b"v9.1.0\n")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::money::COIN;
    use fluxd_consensus::rewards::{block_subsidy, min_dev_fund_amount};
    use fluxd_consensus::upgrades::{
        current_epoch_branch_id, network_upgrade_active, UpgradeIndex, SPROUT_BRANCH_ID,
    };

    #[test]
    fn only_opted_in_regtest_uses_the_cpp_schedule() {
        for network in [Network::Testnet, Network::Mainnet] {
            assert!(params(network, true).is_err());
            let consensus = params(network, false).unwrap().consensus;
            assert_eq!(
                consensus.pon_schedule_origin(),
                consensus.upgrades[UpgradeIndex::Pon.as_usize()].activation_height
            );
        }
        let default = params(Network::Regtest, false).unwrap().consensus;
        assert!(!network_upgrade_active(
            1,
            &default.upgrades,
            UpgradeIndex::Pon
        ));
        let pon = params(Network::Regtest, true).unwrap().consensus;
        assert!(!network_upgrade_active(0, &pon.upgrades, UpgradeIndex::Pon));
        assert!(!default.pon_blocks_active(1));
        assert!(!pon.pon_blocks_active(0));
        for height in [1, 60, 99, 101] {
            assert!(pon.pon_blocks_active(height));
            assert!(!network_upgrade_active(
                height,
                &pon.upgrades,
                UpgradeIndex::Pon
            ));
            assert_eq!(
                current_epoch_branch_id(height, &pon.upgrades),
                SPROUT_BRANCH_ID
            );
        }
        assert_eq!(pon.pon_schedule_origin(), -1);
        assert_eq!(default.fluxnode_start_expiration(1), 60);
        assert_eq!(pon.fluxnode_start_expiration(0), 60);
        assert_eq!(pon.fluxnode_start_expiration(1), 240);
        assert_eq!(min_dev_fund_amount(1, &default), 0);
        assert_eq!(min_dev_fund_amount(0, &pon), 0);
        assert_eq!(min_dev_fund_amount(1, &pon), COIN / 2);
        assert_eq!(block_subsidy(98, &pon), 14 * COIN);
        assert_eq!(block_subsidy(99, &pon), 14 * COIN * 9 / 10);
    }

    #[test]
    fn refuse_to_mix_regtest_histories_on_restart() {
        let existing = tempfile::tempdir().unwrap();
        std::fs::create_dir(existing.path().join("blocks")).unwrap();
        assert!(check_directory(existing.path(), true).is_err());
        check_directory(existing.path(), false).unwrap();
        let fresh = tempfile::tempdir().unwrap();
        check_directory(fresh.path(), true).unwrap();
        std::fs::create_dir(fresh.path().join("db")).unwrap();
        check_directory(fresh.path(), true).unwrap();
        assert!(check_directory(fresh.path(), false).is_err());
    }
}
