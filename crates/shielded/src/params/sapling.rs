use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use fluxd_consensus::params::Network;
use sapling_crypto::circuit::{OutputParameters, SpendParameters};

use super::{sapling_paths, ProvingFile, ShieldedError, SAPLING_OUTPUT, SAPLING_SPEND};

pub struct SaplingProver {
    pub spend: SpendParameters,
    pub output: OutputParameters,
}

#[derive(PartialEq, Eq)]
struct Source {
    path: PathBuf,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    change_time: (i64, i64),
}

impl Source {
    // Metadata can invalidate a cache hit, but never authenticates new bytes.
    fn inspect(file: ProvingFile, path: &Path) -> Result<Self, ShieldedError> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let metadata = file.check_size(path)?;
        Ok(Self {
            path: path.canonicalize()?,
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            change_time: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

struct Cached {
    spend: Source,
    output: Source,
    prover: Arc<SaplingProver>,
}

/// Load only the Sapling keys on first wallet use. Every supported network
/// pins the same pair of digests, so a changed source must verify independently
/// but does not require a second copy of the decoded keys.
pub fn sapling_prover(
    params_dir: &Path,
    network: Network,
) -> Result<Arc<SaplingProver>, ShieldedError> {
    static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

    // Serialize initialization only. Errors leave the previous success (if
    // any) intact, and the caller proves without holding this lock.
    let mut cache = CACHE
        .lock()
        .map_err(|_| ShieldedError::InvalidParams("Sapling prover lock poisoned".into()))?;
    let (spend_path, output_path) = sapling_paths(params_dir, network)?;
    let spend = Source::inspect(SAPLING_SPEND, &spend_path)?;
    let output = Source::inspect(SAPLING_OUTPUT, &output_path)?;
    if let Some(cached) = cache.as_mut() {
        if cached.spend != spend
            || cached.output != output
            || spend.modified.is_none()
            || output.modified.is_none()
        {
            SAPLING_SPEND.verify(&spend_path)?;
            SAPLING_OUTPUT.verify(&output_path)?;
            cached.spend = spend;
            cached.output = output;
        }
        return Ok(Arc::clone(&cached.prover));
    }

    // LocalTxProver::new panics on bad input, which aborts release builds.
    // Use its underlying fallible readers. As in LocalTxProver, point checks
    // are covered by authenticating the entire encoding before use.
    let prover = Arc::new(SaplingProver {
        spend: SAPLING_SPEND.read_verified(&spend_path, |r| SpendParameters::read(r, false))?,
        output: SAPLING_OUTPUT.read_verified(&output_path, |r| OutputParameters::read(r, false))?,
    });
    *cache = Some(Cached {
        spend,
        output,
        prover: Arc::clone(&prover),
    });
    Ok(prover)
}
