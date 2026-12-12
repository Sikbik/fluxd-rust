//! Fixed-length MAC and key derivation helpers for the node.

use std::num::NonZeroU32;

use aws_lc_rs::{hmac, pbkdf2};
use zeroize::Zeroizing;

// Sign directly into a guarded buffer so there is no extra copy in an HMAC Tag.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, key);
    let mut out = Zeroizing::new([0; 32]);
    hmac::sign_to_buffer(&key, data, &mut *out).expect("HMAC-SHA256 fits in 32 bytes");
    *out
}

pub fn hmac_sha512(key: &[u8], data: &[u8]) -> Zeroizing<[u8; 64]> {
    let key = hmac::Key::new(hmac::HMAC_SHA512, key);
    let mut out = Zeroizing::new([0; 64]);
    hmac::sign_to_buffer(&key, data, &mut *out).expect("HMAC-SHA512 fits in 64 bytes");
    out
}

pub fn pbkdf2_hmac_sha512_64(password: &[u8], salt: &[u8], rounds: u32) -> Zeroizing<[u8; 64]> {
    // The original public helper always computed U1, even for a zero round count.
    let iterations = NonZeroU32::new(rounds).unwrap_or(NonZeroU32::MIN);
    let mut out = Zeroizing::new([0; 64]);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA512,
        iterations,
        salt,
        password,
        &mut *out,
    );
    out
}
