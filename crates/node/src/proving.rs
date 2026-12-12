use std::path::Path;

use fluxd_consensus::params::Network;
use fluxd_shielded::{load_proving_params, ShieldedError};

use crate::{configured_p2p_proxy, Config};

pub(super) fn prepare(
    config: &Config,
    fetch: impl FnOnce(&Path, Network) -> Result<(), ShieldedError>,
) -> Result<(), String> {
    if !config.fetch_params || config.no_fetch_params {
        return Ok(());
    }
    // Respect privacy requests even when startup skipped proxy discovery.
    if config.tor || config.proxy.is_some() || configured_p2p_proxy().is_some() {
        load_proving_params(&config.params_dir, config.network).map_err(|err| {
            format!(
                "{err}. Tor/proxy mode disables downloads. Install verified Sapling and Sprout parameters offline in {}.",
                config.params_dir.display()
            )
        })?;
        return Ok(());
    }
    log_info!(
        "Startup: checking shielded proving parameters and fetching missing or invalid files"
    );
    fetch(&config.params_dir, config.network).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_args_from, CliAction};
    use fluxd_shielded::sapling_prover;
    use std::fs;
    use std::sync::{Arc, Barrier};

    fn config(dir: &Path, flags: &[&str]) -> Config {
        let mut args = vec![
            "start".to_string(),
            format!("--data-dir={}", dir.display()),
            format!("--params-dir={}", dir.join("params").display()),
        ];
        args.extend(flags.iter().map(|flag| flag.to_string()));
        let CliAction::Run(config) = parse_args_from(args, false).expect("parse flags") else {
            panic!("expected daemon config");
        };
        config
    }

    fn no_download(_: &Path, _: Network) -> Result<(), ShieldedError> {
        panic!("unexpected parameter download")
    }

    #[test]
    fn consensus_only_and_no_fetch_do_not_require_proving_files() {
        let dir = tempfile::tempdir().unwrap();
        for flags in [
            &[][..],
            &["--tor"],
            &["--fetch-params", "--no-fetch-params", "--tor"],
        ] {
            let config = config(dir.path(), flags);
            prepare(&config, no_download).unwrap();
            fluxd_shielded::load_params(&config.params_dir, config.network).unwrap();
            assert!(!config.params_dir.exists());
        }
    }

    #[test]
    fn privacy_mode_rejects_missing_corrupt_and_unreadable_files_without_download() {
        for privacy in ["--tor", "--proxy=127.0.0.1:9050"] {
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path(), &["--fetch-params", privacy]);
            let params = &config.params_dir;
            let failure = || {
                let err = prepare(&config, no_download).unwrap_err();
                assert!(err.contains("Tor/proxy"), "{err}");
                err
            };
            assert!(failure().contains("missing sapling spend"));
            fs::write(params, b"not a directory").unwrap();
            assert!(matches!(
                load_proving_params(params, config.network),
                Err(ShieldedError::Io(_))
            ));
            failure();
            fs::remove_file(params).unwrap();
            fs::create_dir(params).unwrap();
            fs::write(params.join("sapling-spend.params"), b"short").unwrap();
            fs::write(params.join("sapling-output.params"), b"short").unwrap();
            let startup = failure();
            assert!(startup.contains("size mismatch"));
            let wallet = sapling_prover(params, config.network).err().unwrap();
            assert!(startup.starts_with(&wallet.to_string()), "{startup}");
        }
    }

    #[test]
    fn explicit_direct_fetch_propagates_errors() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), &["--fetch-params"]);
        let err = prepare(&config, |path, network| {
            assert_eq!(path, config.params_dir);
            assert_eq!(network, config.network);
            Err(ShieldedError::Download("download failed".into()))
        })
        .unwrap_err();
        assert_eq!(err, "download failed");
    }

    #[test]
    fn wallet_and_private_startup_reject_same_size_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path(), &["--fetch-params", "--tor"]);
        let params = &config.params_dir;
        fs::create_dir(params).unwrap();
        for (name, bytes) in [
            ("sapling-spend.params", 47_958_396),
            ("sapling-output.params", 3_592_860),
        ] {
            fs::File::create(params.join(name))
                .unwrap()
                .set_len(bytes)
                .unwrap();
        }
        let startup = prepare(&config, no_download).unwrap_err();
        assert!(startup.contains("sha256 mismatch"));
        let wallet = sapling_prover(params, config.network).err().unwrap();
        assert!(startup.starts_with(&wallet.to_string()), "{startup}");
    }

    fn public_params() -> std::path::PathBuf {
        std::env::var_os("FLUXD_PARAMS_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(fluxd_shielded::default_params_dir)
    }

    #[test]
    #[ignore = "requires the public Sapling pair and sprout-groth16.params"]
    fn privacy_mode_accepts_a_verified_local_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path(), &["--fetch-params", "--tor"]);
        config.params_dir = public_params();
        prepare(&config, no_download).unwrap();

        // Retain the verified Sapling pair so startup reaches the Sprout check.
        for file in ["sapling-spend.params", "sapling-output.params"] {
            fs::copy(config.params_dir.join(file), dir.path().join(file)).unwrap();
        }
        config.params_dir = dir.path().to_owned();
        let sprout = config.params_dir.join("sprout-groth16.params");
        fs::write(&sprout, b"short").unwrap();
        let startup = prepare(&config, no_download).unwrap_err();
        let path = fluxd_shielded::sprout_param_path(&config.params_dir, config.network).unwrap();
        let wallet = fluxd_shielded::sprout_proving_key(&path).err().unwrap();
        assert!(startup.contains("parameter file size mismatch"));
        assert!(startup.starts_with(&wallet.to_string()), "{startup}");
    }

    #[test]
    #[ignore = "requires the public Sapling parameters, see scripts/test_sapling_spend.sh"]
    fn retry_and_concurrent_initialization_share_one_verified_prover() {
        let public = public_params();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let spend = path.join("sapling-spend-testnet.params");
        let output = path.join("sapling-output.params");
        let load = || sapling_prover(path, Network::Testnet);
        assert!(matches!(load(), Err(ShieldedError::MissingParams(_))));
        fs::copy(public.join("sapling-spend.params"), &spend).unwrap();
        // Change just the transcript after the decoder's key material. Even
        // successful deserialization must not publish a mismatched pair.
        let original = public.join("sapling-output.params");
        let mut bytes = fs::read(&original).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&output, &bytes).unwrap();
        assert!(matches!(load(), Err(ShieldedError::InvalidParams(e)) if e.contains("sha256")));
        fs::write(&output, fs::read(&original).unwrap()).unwrap();

        let start = Barrier::new(4);
        let prover = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        load().unwrap()
                    })
                })
                .collect();
            let mut results = handles.into_iter().map(|h| h.join().unwrap());
            let first = results.next().unwrap();
            assert!(results.all(|p| Arc::ptr_eq(&first, &p)));
            first
        });
        // A same-length edit to the selected file also invalidates a hit.
        fs::write(&output, &bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&output)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(matches!(load(), Err(ShieldedError::InvalidParams(e)) if e.contains("sha256")));
        fs::copy(&original, &output).unwrap();
        assert!(Arc::ptr_eq(&load().unwrap(), &prover));

        // A network without the testnet alias must independently resolve
        // and validate its own files, even after successful initialization.
        assert!(matches!(
            sapling_prover(path, Network::Mainnet),
            Err(ShieldedError::MissingParams(_))
        ));
        let other = sapling_prover(&public, Network::Mainnet).unwrap();
        assert!(Arc::ptr_eq(&other, &prover));
        fs::write(path.join("sapling-output-testnet.params"), bytes).unwrap();
        assert!(matches!(load(), Err(ShieldedError::InvalidParams(e)) if e.contains("sha256")));
        fs::remove_file(path.join("sapling-output-testnet.params")).unwrap();
        assert!(Arc::ptr_eq(&load().unwrap(), &prover));
    }
}
