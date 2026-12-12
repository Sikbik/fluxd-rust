//! Only authenticated wallet proving keys are cached. Consensus verification
//! uses embedded keys and never needs these files.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bellman::groth16::Parameters;
use bls12_381::Bls12;

use super::{ProvingFile, ShieldedError, SPROUT_GROTH16};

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

struct Cached<T> {
    sources: Vec<Source>,
    prover: Arc<T>,
}

pub(super) struct ProverCache<T>(Mutex<Option<Cached<T>>>);

impl<T> ProverCache<T> {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    // Each cache has a fixed set of parameter digests. A changed source
    // must match those digests even when the decoded key is already cached.
    // The initialization lock is released before the wallet makes a proof.
    pub(super) fn load(
        &self,
        files: &[(ProvingFile, &Path)],
        decode_verified: impl FnOnce() -> Result<T, ShieldedError>,
    ) -> Result<Arc<T>, ShieldedError> {
        let mut slot = self.0.lock().map_err(|_| {
            ShieldedError::InvalidParams("prover initialization lock poisoned".into())
        })?;
        let sources = files
            .iter()
            .map(|(file, path)| Source::inspect(*file, path))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(cached) = slot.as_mut() {
            if cached.sources != sources || sources.iter().any(|s| s.modified.is_none()) {
                for (file, path) in files {
                    file.verify(path)?;
                }
                cached.sources = sources;
            }
            return Ok(Arc::clone(&cached.prover));
        }
        let prover = Arc::new(decode_verified()?);
        *slot = Some(Cached {
            sources,
            prover: Arc::clone(&prover),
        });
        Ok(prover)
    }
}

pub(crate) fn sprout_prover(path: &Path) -> Result<Arc<Parameters<Bls12>>, ShieldedError> {
    static CACHE: ProverCache<Parameters<Bls12>> = ProverCache::new();
    CACHE.load(&[(SPROUT_GROTH16, path)], || {
        SPROUT_GROTH16.read_verified(path, |reader| Parameters::read(reader, false))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand_core::RngCore;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn retry_and_concurrent_reuse_require_authenticated_sources() {
        // A tiny fixed transcript runs the production hashing, early reader
        // termination, source-change and success-only caching paths in CI.
        const KEY: ProvingFile = ProvingFile {
            name: "test",
            testnet_name: "test",
            label: "test",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        let dir = std::env::temp_dir().join(format!(
            "flux-prover-{}-{}",
            std::process::id(),
            rand_core::OsRng.next_u64()
        ));
        fs::create_dir(&dir).unwrap();
        let file = dir.join("first");
        let other = dir.join("second");
        let cache = ProverCache::new();
        let decodes = AtomicUsize::new(0);
        let load = |path: &Path| {
            cache.load(&[(KEY, path)], || {
                decodes.fetch_add(1, Ordering::Relaxed);
                KEY.read_verified(path, |reader| {
                    let mut first = [0];
                    reader.read_exact(&mut first)?;
                    Ok(first[0])
                })
            })
        };
        assert!(load(&file).is_err());
        fs::write(&file, b"abx").unwrap();
        assert!(matches!(load(&file), Err(ShieldedError::InvalidParams(_))));
        fs::write(&file, b"abc").unwrap();
        let provers = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| load(&file).unwrap()))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(*provers[0], b'a');
        assert!(provers.iter().all(|key| Arc::ptr_eq(key, &provers[0])));
        // A same-length rewrite at the selected path must also be verified.
        // Set a distinct timestamp explicitly for filesystems with coarse clocks.
        fs::write(&file, b"abd").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000))
            .unwrap();
        assert!(matches!(load(&file), Err(ShieldedError::InvalidParams(_))));
        fs::write(&file, b"abc").unwrap();
        assert!(Arc::ptr_eq(&load(&file).unwrap(), &provers[0]));
        fs::write(&other, b"abd").unwrap();
        assert!(load(&other).is_err());
        fs::write(&other, b"abc").unwrap();
        assert!(Arc::ptr_eq(&load(&other).unwrap(), &provers[0]));
        assert_eq!(decodes.load(Ordering::Relaxed), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires an explicit test directory with the Sprout proving file"]
    fn load_pinned_sprout_key_after_missing_file() {
        let dir = PathBuf::from(
            std::env::var_os("FLUXD_TEST_PARAMS_DIR").expect("test params directory"),
        );
        assert!(sprout_prover(&dir.join("nonexistent.params")).is_err());
        let path = dir.join(SPROUT_GROTH16.name);
        let initial = sprout_prover(&path).unwrap();
        assert!(Arc::ptr_eq(&initial, &sprout_prover(&path).unwrap()));
    }
}
