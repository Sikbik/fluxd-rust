//! Initial download gates are local operating policy, never block validity.
//! Use the *applied* chain's work for every consumer. The tolerated lag
//! remains specific to the activity, including the existing regtest rules.
use fluxd_chainstate::index::ChainTip;
use fluxd_consensus::{params::Network, ConsensusParams};

#[derive(Clone, Copy, Debug)]
pub(crate) enum Activity {
    Relay {
        tip_age: i64,
    },
    #[cfg(any(feature = "operator", test))]
    Wallet {
        tip_age: i64,
    },
    Mint {
        tip_age: i64,
    },
    Confirm,
    #[cfg(any(feature = "operator", test))]
    Template,
    Status,
}

impl Activity {
    pub(crate) fn waiting(
        self,
        params: &ConsensusParams,
        tip: Option<&ChainTip>,
        headers: i32,
    ) -> bool {
        let regtest = params.network == Network::Regtest;
        if params.minimum_chain_work != [0; 32]
            && tip.is_none_or(|block| !block.meets_minimum_work(params))
        {
            return true;
        }
        let height = tip.map_or(0, |block| block.height);
        let gap = headers.saturating_sub(height);
        match self {
            Self::Relay { tip_age } => {
                tip.is_none() || (!regtest && (height <= 0 || gap > 100 || tip_age > 86_400))
            }
            #[cfg(any(feature = "operator", test))]
            Self::Wallet { tip_age } => {
                gap > 6 || (!regtest && (height <= 0 || headers <= 0 || tip_age > 7200))
            }
            Self::Mint { tip_age } => tip.is_none() || (!regtest && (gap > 1 || tip_age > 86_400)),
            Self::Confirm => tip.is_none() || gap > 2,
            #[cfg(any(feature = "operator", test))]
            Self::Template => false,
            Self::Status => tip.is_none() || gap > 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fluxd_consensus::consensus_params;

    fn block(height: i32, work: u8) -> ChainTip {
        let mut chainwork = [0; 32];
        chainwork[31] = work;
        ChainTip {
            height,
            hash: [7; 32],
            chainwork,
        }
    }

    #[test]
    fn all_consumers_require_applied_minimum_work_even_with_matching_headers() {
        for network in [Network::Mainnet, Network::Testnet, Network::Regtest] {
            let mut params = consensus_params(network);
            params.minimum_chain_work = [0; 32];
            params.minimum_chain_work[0] = 15;
            for activity in [
                Activity::Status,
                Activity::Confirm,
                Activity::Mint { tip_age: 1 },
                Activity::Wallet { tip_age: 1 },
                Activity::Template,
                Activity::Relay { tip_age: 1 },
            ] {
                assert!(activity.waiting(&params, None, 500), "{activity:?}");
                assert!(
                    activity.waiting(&params, Some(&block(500, 14)), 500),
                    "{activity:?}"
                );
                assert!(
                    !activity.waiting(&params, Some(&block(500, 15)), 500),
                    "{activity:?}"
                );
            }
        }
    }

    #[test]
    fn consumers_keep_distinct_lag_and_age_limits() {
        let mut params = consensus_params(Network::Mainnet);
        params.minimum_chain_work = [0; 32];
        let block = block(200, 1);
        let tip = Some(&block);
        for (gate, limit) in [
            (Activity::Status, 0),
            (Activity::Mint { tip_age: 86_400 }, 1),
            (Activity::Confirm, 2),
            (Activity::Wallet { tip_age: 7200 }, 6),
            (Activity::Relay { tip_age: 86_400 }, 100),
        ] {
            assert!(!gate.waiting(&params, tip, 200 + limit));
            assert!(gate.waiting(&params, tip, 201 + limit));
        }
        for gate in [
            Activity::Mint { tip_age: 86_401 },
            Activity::Relay { tip_age: 86_401 },
            Activity::Wallet { tip_age: 7201 },
        ] {
            assert!(gate.waiting(&params, tip, 200));
        }
    }
}
