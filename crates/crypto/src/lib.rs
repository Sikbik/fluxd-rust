//! Key derivation and system randomness shared by transport and signing code.

pub mod crypto_rng;
mod kdf;

pub use kdf::{hmac_sha256, hmac_sha512, pbkdf2_hmac_sha512_64};
