use std::fs::{self, File};
#[cfg(feature = "fetch-params")]
use std::io::Write;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use bellman::groth16::{prepare_verifying_key, PreparedVerifyingKey, VerifyingKey};
use bls12_381::Bls12;
use fluxd_consensus::params::Network;
use sha2::{Digest, Sha256};

use crate::{ShieldedError, ShieldedParams};

mod prover;
mod sapling;
pub(crate) use prover::sprout_prover;
pub use sapling::{sapling_prover, SaplingProver};

#[cfg(feature = "fetch-params")]
const PARAMS_BASE_URL: &str = "https://images.runonflux.io/fluxd/chain-params";

#[derive(Clone, Copy)]
struct ProvingFile {
    name: &'static str,
    testnet_name: &'static str,
    label: &'static str,
    bytes: u64,
    sha256: &'static str,
}

const SAPLING_SPEND: ProvingFile = ProvingFile {
    name: "sapling-spend.params",
    testnet_name: "sapling-spend-testnet.params",
    label: "sapling spend",
    bytes: 47_958_396,
    sha256: "8e48ffd23abb3a5fd9c5589204f32d9c31285a04b78096ba40a79b75677efc13",
};
const SAPLING_OUTPUT: ProvingFile = ProvingFile {
    name: "sapling-output.params",
    testnet_name: "sapling-output-testnet.params",
    label: "sapling output",
    bytes: 3_592_860,
    sha256: "2f0ebbcbb9bb0bcffe95a397e7eba89c29eb4dde6191c339db88570e3f3fb0e4",
};
const SPROUT_GROTH16: ProvingFile = ProvingFile {
    name: "sprout-groth16.params",
    testnet_name: "sprout-groth16-testnet.params",
    label: "sprout groth16",
    bytes: 725_523_612,
    sha256: "b685d700c60328498fbde589c8c7c484c722b788b265b72af448a5bf0ee55b50",
};

const SAPLING_SPEND_IC_LEN: usize = 8;
const SAPLING_OUTPUT_IC_LEN: usize = 6;
const SPROUT_GROTH16_IC_LEN: usize = 10;

/// Embedded Groth16 verifying keys (4,908 bytes total), matching byte 0..N of the canonical
/// Zcash/Flux Sapling Spend (1,636 B), Sapling Output (1,444 B), and Sprout Groth16 (1,828 B)
/// parameter files (verified identical against both `images.runonflux.io` and `download.z.cash`).
/// Eliminates the 777 MB proving-key download for full consensus verification (Zebra-style).
const EMBEDDED_SAPLING_SPEND_VK: &[u8] = include_bytes!("../params/sapling-spend.vk");
const EMBEDDED_SAPLING_OUTPUT_VK: &[u8] = include_bytes!("../params/sapling-output.vk");
const EMBEDDED_SPROUT_GROTH16_VK: &[u8] = include_bytes!("../params/sprout-groth16.vk");

#[derive(Debug)]
pub struct ParamPaths {
    pub spend: PathBuf,
    pub output: PathBuf,
    pub sprout: PathBuf,
}

pub fn default_params_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("Library/Application Support/ZcashParams");
        }
    }

    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("ZcashParams");
        }
    }

    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".zcash-params");
    }

    PathBuf::from(".zcash-params")
}

/// Loads the embedded Groth16 verifying keys directly from the binary (~1 ms, zero disk/network I/O).
pub fn load_embedded_params() -> Result<ShieldedParams, ShieldedError> {
    let spend_vk = read_verifying_key_from_reader(
        EMBEDDED_SAPLING_SPEND_VK,
        SAPLING_SPEND_IC_LEN,
        "embedded sapling spend",
    )?;
    let output_vk = read_verifying_key_from_reader(
        EMBEDDED_SAPLING_OUTPUT_VK,
        SAPLING_OUTPUT_IC_LEN,
        "embedded sapling output",
    )?;
    let sprout_vk = read_verifying_key_from_reader(
        EMBEDDED_SPROUT_GROTH16_VK,
        SPROUT_GROTH16_IC_LEN,
        "embedded sprout groth16",
    )?;

    Ok(ShieldedParams {
        spend_vk,
        output_vk,
        sprout_vk,
    })
}

/// Loads consensus verifying keys strictly from the compiled-in embedded keys.
///
/// On-disk parameter files in `params_dir` are never used to override consensus
/// verifying keys; use [`load_proving_params`] strictly for wallet proving.
pub fn load_params(_params_dir: &Path, _network: Network) -> Result<ShieldedParams, ShieldedError> {
    load_embedded_params()
}

/// Resolves and verifies on-disk proving parameter files strictly for wallet proving.
///
/// Every file's exact byte length and full SHA-256 digest are verified directly
/// against canonical constants rather than trusting mutable metadata markers.
pub fn load_proving_params(
    params_dir: &Path,
    network: Network,
) -> Result<ParamPaths, ShieldedError> {
    let (spend, output) = sapling_paths(params_dir, network)?;
    SAPLING_SPEND.verify(&spend)?;
    SAPLING_OUTPUT.verify(&output)?;
    let sprout = sprout_param_path(params_dir, network)?;
    SPROUT_GROTH16.verify(&sprout)?;
    Ok(ParamPaths {
        spend,
        output,
        sprout,
    })
}

/// Resolve the same source for startup verification and local spending.
/// Only an absent testnet file allows selection of the mainnet filename.
pub fn sprout_param_path(dir: &Path, network: Network) -> Result<PathBuf, ShieldedError> {
    SPROUT_GROTH16.resolve(dir, network)
}

fn sapling_paths(dir: &Path, network: Network) -> Result<(PathBuf, PathBuf), ShieldedError> {
    Ok((
        SAPLING_SPEND.resolve(dir, network)?,
        SAPLING_OUTPUT.resolve(dir, network)?,
    ))
}

impl ProvingFile {
    fn primary(self, network: Network) -> &'static str {
        if network == Network::Testnet {
            self.testnet_name
        } else {
            self.name
        }
    }

    fn resolve(self, dir: &Path, network: Network) -> Result<PathBuf, ShieldedError> {
        let primary = self.primary(network);
        let path = dir.join(primary);
        // Only an absent testnet file permits fallback. A broken link or an
        // inaccessible primary must surface its own error.
        match fs::symlink_metadata(&path) {
            Ok(_) => return Ok(path),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        if primary != self.name {
            let fallback = dir.join(self.name);
            if fallback.try_exists()? {
                return Ok(fallback);
            }
        }
        Err(ShieldedError::MissingParams(format!(
            "missing {} parameters ({primary}) in {}",
            self.label,
            dir.display()
        )))
    }

    fn check_size(self, path: &Path) -> Result<fs::Metadata, ShieldedError> {
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() || metadata.len() != self.bytes {
            return Err(ShieldedError::InvalidParams(format!(
                "{} parameter file size mismatch for {} (expected {} bytes, got {})",
                self.label,
                path.display(),
                self.bytes,
                metadata.len()
            )));
        }
        Ok(metadata)
    }

    fn verify(self, path: &Path) -> Result<(), ShieldedError> {
        self.read_verified(path, |_| Ok(()))
    }

    // Hash exactly the bytes supplied to the fallible decoder, including the
    // trailing transcript it leaves unread. Never reopen a checked path to
    // decode it or retain a second, serialized copy of the proving keys.
    fn read_verified<T>(
        self,
        path: &Path,
        decode: impl FnOnce(&mut dyn Read) -> io::Result<T>,
    ) -> Result<T, ShieldedError> {
        self.check_size(path)?;
        let mut source = HashReader {
            file: File::open(path)?.take(self.bytes + 1),
            hash: Sha256::new(),
        };
        let value = decode(&mut BufReader::with_capacity(64 * 1024, &mut source));
        io::copy(&mut source, &mut io::sink())?;
        if source.file.limit() != 1 {
            return Err(ShieldedError::InvalidParams(format!(
                "{} parameter file changed size while reading {}",
                self.label,
                path.display()
            )));
        }
        let actual = hex_lower(&source.hash.finalize());
        if actual != self.sha256 {
            return Err(ShieldedError::InvalidParams(format!(
                "sha256 mismatch for {} (expected {}, got {actual})",
                path.display(),
                self.sha256
            )));
        }
        value.map_err(ShieldedError::Io)
    }
}

struct HashReader {
    file: io::Take<File>,
    hash: Sha256,
}

impl Read for HashReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

fn read_verifying_key_from_reader<R: Read>(
    mut reader: R,
    expected_ic_len: usize,
    label: &str,
) -> Result<PreparedVerifyingKey<Bls12>, ShieldedError> {
    let vk = VerifyingKey::<Bls12>::read(&mut reader).map_err(|err| {
        ShieldedError::InvalidParams(format!("failed to read {label} verifying key: {err}"))
    })?;
    if vk.ic.len() != expected_ic_len {
        return Err(ShieldedError::InvalidParams(format!(
            "unexpected {label} verifying key input count (expected {expected_ic_len}, got {})",
            vk.ic.len()
        )));
    }
    Ok(prepare_verifying_key(&vk))
}

#[cfg(feature = "fetch-params")]
pub fn fetch_params(params_dir: &Path, network: Network) -> Result<(), ShieldedError> {
    fs::create_dir_all(params_dir)?;
    for param in [SAPLING_SPEND, SAPLING_OUTPUT, SPROUT_GROTH16] {
        match param
            .resolve(params_dir, network)
            .and_then(|path| param.verify(&path))
        {
            Ok(()) => continue,
            Err(ShieldedError::MissingParams(_) | ShieldedError::InvalidParams(_)) => {}
            Err(err) => return Err(err),
        }
        let name = param.primary(network);
        let tmp = params_dir.join(format!("{name}.dl"));
        download_parts(name, &tmp)?;
        param.verify(&tmp)?;
        fs::rename(&tmp, params_dir.join(name))?;
    }
    Ok(())
}

#[cfg(feature = "fetch-params")]
fn download_parts(name: &str, dest: &Path) -> Result<(), ShieldedError> {
    let part1_url = format!("{PARAMS_BASE_URL}/{name}.part.1");
    let part2_url = format!("{PARAMS_BASE_URL}/{name}.part.2");

    let mut file = File::create(dest)?;
    download_into(&part1_url, &mut file)?;
    download_into(&part2_url, &mut file)?;
    file.flush()?;
    Ok(())
}

#[cfg(feature = "fetch-params")]
fn download_into(url: &str, writer: &mut impl Write) -> Result<(), ShieldedError> {
    let mut response = minreq::get(url)
        .send_lazy()
        .map_err(|err| ShieldedError::Download(format!("download failed: {url} ({err})")))?;
    if response.status_code != 200 {
        return Err(ShieldedError::Download(format!(
            "download failed: {url} (HTTP {})",
            response.status_code
        )));
    }
    io::copy(&mut response, writer)?;
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(hex_digit(byte >> 4));
        out.push(hex_digit(byte & 0x0f));
    }
    out
}

fn hex_digit(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        _ => (b'a' + (value - 10)) as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bls12_381::{G1Affine, G2Affine};

    #[test]
    fn sprout_wallet_and_startup_select_the_same_file_and_report_the_same_errors() {
        use rand_core::RngCore;
        let dir = std::env::temp_dir().join(format!(
            "fluxd-sprout-{}-{}",
            std::process::id(),
            rand_core::OsRng.next_u64()
        ));
        fs::create_dir(&dir).unwrap();
        let resolve = || sprout_param_path(&dir, Network::Testnet);
        assert!(matches!(resolve(), Err(ShieldedError::MissingParams(_))));
        let fallback = dir.join(SPROUT_GROTH16.name);
        let primary = dir.join(SPROUT_GROTH16.testnet_name);
        fs::write(&fallback, b"short").unwrap();
        assert_eq!(resolve().unwrap(), fallback);
        let compare = |path: &Path| {
            let startup = SPROUT_GROTH16.verify(path).unwrap_err().to_string();
            let wallet = crate::sprout_proving_key(path).err().unwrap().to_string();
            assert_eq!(startup, wallet);
        };
        compare(&fallback);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("missing"), &primary).unwrap();
            assert_eq!(resolve().unwrap(), primary);
            compare(&primary);
            fs::remove_file(&primary).unwrap();
        }
        fs::write(&primary, b"incomplete").unwrap();
        assert_eq!(resolve().unwrap(), primary);
        compare(&primary);
        assert_eq!(sprout_param_path(&dir, Network::Regtest).unwrap(), fallback);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_verifying_key_reads_prefix_without_loading_proving_key_tail() {
        let vk = VerifyingKey::<Bls12> {
            alpha_g1: G1Affine::generator(),
            beta_g1: G1Affine::generator(),
            beta_g2: G2Affine::generator(),
            gamma_g2: G2Affine::generator(),
            delta_g1: G1Affine::generator(),
            delta_g2: G2Affine::generator(),
            ic: vec![G1Affine::generator(); SAPLING_SPEND_IC_LEN],
        };
        let mut bytes = Vec::new();
        vk.write(&mut bytes).expect("serialize verifying key");
        let vk_len = bytes.len();
        // Append trailing garbage mimicking a multi-megabyte proving key tail.
        bytes.extend_from_slice(&[0xffu8; 4096]);

        let mut cursor = io::Cursor::new(&bytes);
        let _prepared =
            read_verifying_key_from_reader(&mut cursor, SAPLING_SPEND_IC_LEN, "test spend")
                .expect("read verifying key");
        assert_eq!(cursor.position() as usize, vk_len);

        // Wrong expected IC count must fail cleanly.
        let err = read_verifying_key_from_reader(
            io::Cursor::new(&bytes),
            SAPLING_OUTPUT_IC_LEN,
            "test output",
        );
        assert!(err.is_err());
    }

    #[test]
    fn load_params_ignores_modified_on_disk_files_and_uses_embedded_keys() {
        let dir = std::env::temp_dir().join(format!(
            "fluxd-shielded-embedded-only-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create temp params dir");

        // Write deliberately corrupted parameter files + spoofed .sha256 markers.
        for param in [SAPLING_SPEND, SAPLING_OUTPUT, SPROUT_GROTH16] {
            let (name, sha) = (param.name, param.sha256);
            let file_path = dir.join(name);
            fs::write(&file_path, b"corrupted-verifying-key-data").expect("write bogus param");
            fs::write(
                dir.join(format!("{name}.sha256")),
                format!("{sha}\n28\n0\n"),
            )
            .expect("write spoofed marker");
        }

        // Consensus verification loading MUST ignore on-disk files and succeed with embedded keys.
        let _params = load_params(&dir, Network::Mainnet)
            .expect("load_params must always load embedded verifying keys");

        // Wallet proving param loading MUST still reject modified on-disk files.
        let proving_err = load_proving_params(&dir, Network::Mainnet)
            .expect_err("load_proving_params must reject modified on-disk files");
        assert!(matches!(proving_err, ShieldedError::InvalidParams(_)));

        let _ = fs::remove_dir_all(&dir);
    }
}
