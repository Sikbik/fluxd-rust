use std::path::Path;
use std::sync::Arc;

use fluxd_consensus::params::Network;
use sapling_crypto::circuit::{OutputParameters, SpendParameters};

use super::prover::ProverCache;
use super::{sapling_paths, ShieldedError, SAPLING_OUTPUT, SAPLING_SPEND};

pub struct SaplingProver {
    pub spend: SpendParameters,
    pub output: OutputParameters,
}

/// Load the wallet keys on first use. The three networks pin the same
/// digests. Changed parameter files must be authenticated independently.
pub fn sapling_prover(
    params_dir: &Path,
    network: Network,
) -> Result<Arc<SaplingProver>, ShieldedError> {
    static CACHE: ProverCache<SaplingProver> = ProverCache::new();
    let (spend, output) = sapling_paths(params_dir, network)?;
    CACHE.load(
        &[(SAPLING_SPEND, &spend), (SAPLING_OUTPUT, &output)],
        || {
            Ok(SaplingProver {
                spend: SAPLING_SPEND.read_verified(&spend, |r| SpendParameters::read(r, false))?,
                output: SAPLING_OUTPUT
                    .read_verified(&output, |r| OutputParameters::read(r, false))?,
            })
        },
    )
}
