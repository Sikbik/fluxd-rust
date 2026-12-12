//! Fail-closed OS CSPRNG helpers, blinded `secp256k1` signing context, and hedged RFC 6979 ECDSA.
//!
//! All wallet keys, HD seeds, hash vault preimages, KDF salts, DEKs, AEAD nonces, and ECDSA
//! signing extra entropy flow through the operating system kernel CSPRNG (`getrandom` via
//! `rand::rngs::OsRng`) with explicit error propagation and degenerate-output sanity checks.

use std::sync::OnceLock;

use fluxd_log::log_warn;
use rand::rngs::OsRng;
use rand::RngCore;
use secp256k1::ecdsa::{RecoverableSignature, Signature};
use secp256k1::{Message, Secp256k1, SecretKey};
use zeroize::{Zeroize, Zeroizing};

/// Minimum buffer length at which we enforce the degenerate constant-byte sanity check.
/// For `N >= 12` (covering 96-bit AEAD nonces, 128-bit KDF salts, and 256-bit keys/seeds),
/// the probability of all bytes being identical from a healthy CSPRNG is `256 / 256^N <= 2^-88`
/// (`2^-120` for 16B salts, `2^-248` for 32B keys/seeds), giving zero false positives while
/// catching broken or stubbed zero-returning entropy sources immediately.
const MIN_DEGENERACY_CHECK_LEN: usize = 12;

/// Validates that a CSPRNG buffer is non-degenerate (not all identical bytes for `len >= 12`).
fn check_non_degenerate(buf: &[u8]) -> Result<(), String> {
    if buf.len() >= MIN_DEGENERACY_CHECK_LEN && buf.iter().all(|&b| b == buf[0]) {
        return Err(format!(
            "OS CSPRNG returned degenerate constant {} byte(s); refusing weak entropy",
            buf.len()
        ));
    }
    Ok(())
}

/// Fills `buf` from a caller-provided fallible RNG and enforces the non-degeneracy check.
fn fill_checked_with_rng<R: RngCore + ?Sized>(rng: &mut R, buf: &mut [u8]) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    if let Err(err) = rng.try_fill_bytes(buf) {
        buf.zeroize();
        return Err(format!("OS CSPRNG entropy failure: {err}"));
    }
    if let Err(err) = check_non_degenerate(buf) {
        buf.zeroize();
        return Err(err);
    }
    Ok(())
}

/// Fills `buf` directly from the OS kernel CSPRNG (`OsRng::try_fill_bytes`) and fails closed
/// on any OS error or degenerate all-identical-byte output (for buffers of 12+ bytes).
pub fn fill_os_random(buf: &mut [u8]) -> Result<(), String> {
    let mut rng = OsRng;
    fill_checked_with_rng(&mut rng, buf)
}

/// Allocates a `Zeroizing<[u8; N]>` filled from the OS kernel CSPRNG with fail-closed error
/// handling and degenerate-output protection.
pub fn random_array<const N: usize>() -> Result<Zeroizing<[u8; N]>, String> {
    let mut out = Zeroizing::new([0u8; N]);
    fill_os_random(out.as_mut())?;
    Ok(out)
}

/// Generates a uniformly distributed `secp256k1::SecretKey` via unbiased rejection sampling
/// over 256-bit OS CSPRNG entropy, zeroizing all intermediate buffers.
pub fn generate_secp256k1_secret() -> Result<SecretKey, String> {
    for _ in 0..100 {
        let seed = random_array::<32>()?;
        if let Ok(sk) = SecretKey::from_slice(seed.as_ref()) {
            return Ok(sk);
        }
    }
    Err("failed to generate valid secp256k1 secret key from OS CSPRNG".to_string())
}

/// Returns the process-wide `secp256k1` context randomized with 256 bits of OS CSPRNG entropy
/// via `seeded_randomize` for side-channel scalar blinding (matching Bitcoin Core).
pub fn randomized_secp() -> &'static Secp256k1<secp256k1::All> {
    static SECP: OnceLock<Secp256k1<secp256k1::All>> = OnceLock::new();
    SECP.get_or_init(|| {
        let mut secp = Secp256k1::new();
        let seed = random_array::<32>()
            .expect("OS CSPRNG unavailable while initializing secp256k1 context");
        secp.seeded_randomize(&seed);
        secp
    })
}

/// Signs `msg` using hedged RFC 6979 ECDSA (`sign_ecdsa_with_noncedata`) with 256 bits of fresh
/// OS CSPRNG extra entropy blended into the RFC 6979 nonce derivation, on the blinded context.
///
/// Combines deterministic RFC 6979 nonce safety (never repeats nonces across distinct messages
/// even under RNG compromise) with per-signature randomization defending against differential
/// power and fault-injection side-channel attacks.
pub fn sign_ecdsa_hedged(msg: &Message, sk: &SecretKey) -> Result<Signature, String> {
    let aux = random_array::<32>()?;
    Ok(randomized_secp().sign_ecdsa_with_noncedata(msg, sk, &aux))
}

/// Signs `msg` using hedged RFC 6979 recoverable ECDSA (`sign_ecdsa_recoverable_with_noncedata`)
/// with 256 bits of fresh OS CSPRNG extra entropy on the blinded `secp256k1` context.
pub fn sign_ecdsa_recoverable_hedged(
    msg: &Message,
    sk: &SecretKey,
) -> Result<RecoverableSignature, String> {
    let aux = random_array::<32>()?;
    Ok(randomized_secp().sign_ecdsa_recoverable_with_noncedata(msg, sk, &aux))
}

/// Hedged recoverable ECDSA for infallible helper signatures: uses fresh 256-bit OS entropy
/// when available and falls back safely to pure deterministic RFC 6979 on the blinded context.
pub fn sign_ecdsa_recoverable_hedged_or_rfc6979(
    msg: &Message,
    sk: &SecretKey,
) -> RecoverableSignature {
    let secp = randomized_secp();
    match random_array::<32>() {
        Ok(aux) => secp.sign_ecdsa_recoverable_with_noncedata(msg, sk, &aux),
        Err(_) => secp.sign_ecdsa_recoverable(msg, sk),
    }
}

/// Disables OS core dumps (`RLIMIT_CORE = 0`, plus `PR_SET_DUMPABLE = 0` on Linux) so wallet
/// keys and unlocked secrets in memory cannot be written to disk or piped to crash handlers.
pub fn disable_core_dumps() {
    #[cfg(all(
        unix,
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "macos")
    ))]
    {
        #[repr(C)]
        struct Rlimit {
            rlim_cur: u64,
            rlim_max: u64,
        }
        // RLIMIT_CORE is 4 on both Linux (all mainstream 64-bit ABIs) and macOS.
        const RLIMIT_CORE: i32 = 4;
        extern "C" {
            fn setrlimit(resource: i32, rlim: *const Rlimit) -> i32;
        }
        let zero = Rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `zero` is a valid `repr(C)` `rlimit` struct matching the platform ABI.
        let rc = unsafe { setrlimit(RLIMIT_CORE, &zero) };
        if rc != 0 {
            log_warn!("disable_core_dumps: setrlimit(RLIMIT_CORE, 0) failed (rc={rc})");
        }
    }
    #[cfg(target_os = "linux")]
    {
        // PR_SET_DUMPABLE = 4 on Linux prevents core dumps even when kernel.core_pattern pipes
        // to an external crash collector (e.g. systemd-coredump) and blocks non-root ptrace.
        const PR_SET_DUMPABLE: i32 = 4;
        extern "C" {
            fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
        }
        // SAFETY: `prctl(PR_SET_DUMPABLE, 0, ...)` takes only integer flags with no pointers.
        let rc = unsafe { prctl(PR_SET_DUMPABLE, 0, 0, 0, 0) };
        if rc != 0 {
            log_warn!("disable_core_dumps: prctl(PR_SET_DUMPABLE, 0) failed (rc={rc})");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    struct ConstantRng(u8);
    impl RngCore for ConstantRng {
        fn next_u32(&mut self) -> u32 {
            u32::from_le_bytes([self.0; 4])
        }
        fn next_u64(&mut self) -> u64 {
            u64::from_le_bytes([self.0; 8])
        }
        fn fill_bytes(&mut self, dest: &mut [u8]) {
            dest.fill(self.0);
        }
        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
            dest.fill(self.0);
            Ok(())
        }
    }

    struct FailingRng;
    impl RngCore for FailingRng {
        fn next_u32(&mut self) -> u32 {
            0
        }
        fn next_u64(&mut self) -> u64 {
            0
        }
        fn fill_bytes(&mut self, _dest: &mut [u8]) {}
        fn try_fill_bytes(&mut self, _dest: &mut [u8]) -> Result<(), rand::Error> {
            Err(rand::Error::new("simulated kernel entropy failure"))
        }
    }

    #[test]
    fn fill_checked_rejects_degenerate_and_failing_rng_and_zeroizes() {
        let mut buf = [0xAAu8; 32];
        let err = fill_checked_with_rng(&mut ConstantRng(0x00), &mut buf)
            .expect_err("all-zero 32B must fail closed");
        assert!(err.contains("degenerate"));
        assert_eq!(buf, [0u8; 32]);

        let mut buf_ff = [0x11u8; 16];
        let err_ff = fill_checked_with_rng(&mut ConstantRng(0xFF), &mut buf_ff)
            .expect_err("all-FF 16B must fail closed");
        assert!(err_ff.contains("degenerate"));
        assert_eq!(buf_ff, [0u8; 16]);

        let mut buf_nonce = [0x22u8; 12];
        let err_nonce = fill_checked_with_rng(&mut ConstantRng(0x00), &mut buf_nonce)
            .expect_err("all-zero 12B AEAD nonce must fail closed");
        assert!(err_nonce.contains("degenerate"));
        assert_eq!(buf_nonce, [0u8; 12]);

        let mut buf_fail = [0x55u8; 32];
        let err_fail = fill_checked_with_rng(&mut FailingRng, &mut buf_fail)
            .expect_err("OS RNG failure must fail closed");
        assert!(err_fail.contains("OS CSPRNG entropy failure"));
        assert_eq!(buf_fail, [0u8; 32]);
    }

    #[test]
    fn os_keygen_produces_distinct_valid_secp256k1_keys() {
        let mut seen = HashSet::new();
        for _ in 0..32 {
            let sk = generate_secp256k1_secret().expect("valid secp256k1 key");
            let bytes = Zeroizing::new(sk.secret_bytes());
            assert!(
                seen.insert(*bytes),
                "generated keys must be unique across draws"
            );
        }
    }

    #[test]
    fn hedged_ecdsa_produces_valid_distinct_signatures_for_same_message() {
        let sk = generate_secp256k1_secret().expect("sk");
        let pk = secp256k1::PublicKey::from_secret_key(randomized_secp(), &sk);
        let msg = Message::from_digest([0x42u8; 32]);

        let sig1 = sign_ecdsa_hedged(&msg, &sk).expect("sig1");
        let sig2 = sign_ecdsa_hedged(&msg, &sk).expect("sig2");
        assert_ne!(
            sig1.serialize_compact(),
            sig2.serialize_compact(),
            "hedged RFC 6979 should blend fresh 256-bit OS entropy per signature"
        );
        randomized_secp()
            .verify_ecdsa(&msg, &sig1, &pk)
            .expect("sig1 verifies");
        randomized_secp()
            .verify_ecdsa(&msg, &sig2, &pk)
            .expect("sig2 verifies");

        let rec1 = sign_ecdsa_recoverable_hedged(&msg, &sk).expect("rec1");
        let rec2 = sign_ecdsa_recoverable_hedged(&msg, &sk).expect("rec2");
        assert_ne!(rec1.serialize_compact(), rec2.serialize_compact());
        assert_eq!(
            randomized_secp().recover_ecdsa(&msg, &rec1).expect("rec1"),
            pk
        );
        assert_eq!(
            randomized_secp().recover_ecdsa(&msg, &rec2).expect("rec2"),
            pk
        );
    }
}
