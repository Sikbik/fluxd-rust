//! Pure-Rust async Tor ControlPort client (`ADD_ONION`, `PROTOCOLINFO`, `SAFECOOKIE` /
//! `HASHEDPASSWORD` / `NULL`), Tor v3 `.onion` SHA3-256 checksum codec, and isolated
//! `OnionAddrBook` for the BIP 155 `addrv2` `.onion` mesh.
//!
//! Uses only workspace-standard crates (`tokio`, `rand`, `zeroize`, `base64`, `serde`,
//! `fluxd_primitives::hash::sha256`) with zero external dependencies.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use fluxd_primitives::hash::sha256;
use rand::seq::SliceRandom;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{timeout_at, Duration, Instant};
use zeroize::{Zeroize, Zeroizing};

/// Default local Tor ControlPort (`127.0.0.1:9051`).
pub const DEFAULT_TOR_CONTROL_PORT: u16 = 9051;
/// Hard cap on `--tor-password-file` size (4 KiB).
pub const MAX_TOR_PASSWORD_FILE_BYTES: usize = 4096;
/// Persistent Tor v3 hidden-service private key file stored under `<data-dir>` (mode `0600`).
pub const ONION_KEY_FILE_NAME: &str = "onion_v3_private_key";
/// Isolated `.onion` v3 peer address book stored under `<data-dir>` (NEVER merged with `peers.dat`).
pub const ONION_PEERS_FILE_NAME: &str = "onion_peers.dat";
/// Hard cap on entries retained in `OnionAddrBook`.
pub const MAX_ONION_PEERS: usize = 512;
/// Maximum Tor v3 `.onion` peer entries accepted per announcing peer / batch.
pub const MAX_ONION_ADDRS_PER_PEER: usize = 32;

const ONION_PEERS_VERSION: u32 = 1;
const PROVEN_ONION_DEMOTE_FAILURES: u32 = 5;
const ONION_HARD_EXPIRE_FAILURES: u32 = 10;
const PROVEN_ONION_STALE_SECS: u64 = 7 * 86_400;
const ONION_EVICTION_BUCKETS: usize = 16;
const ONION_EVICTION_SAMPLE_SIZE: usize = 8;
const ONION_OUTBOUND_HARVEST_BURST: f64 = 64.0;
const ONION_OUTBOUND_HARVEST_RATE_PER_SEC: f64 = 0.25;
const MAX_CONTROL_LINE_BYTES: usize = 8 * 1024;
const MAX_CONTROL_REPLY_LINES: usize = 256;
const MAX_CONTROL_REPLY_BYTES: usize = 64 * 1024;
const MAX_SKIPPED_ASYNC_EVENTS: usize = 64;
const DEFAULT_CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
const RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_PERSISTED_KEY_FILE_BYTES: usize = 1024;

const TOR_SAFECOOKIE_SERVER_KEY: &[u8] =
    b"Tor safe cookie authentication server-to-controller hash";
const TOR_SAFECOOKIE_CLIENT_KEY: &[u8] =
    b"Tor safe cookie authentication controller-to-server hash";
const ONION_V3_CHECKSUM_PREFIX: &[u8] = b".onion checksum";
const ONION_V3_VERSION: u8 = 0x03;
const ONION_V3_KEY_PREFIX: &str = "ED25519-V3:";

/// Returns the default Tor ControlPort socket address (`127.0.0.1:9051`).
pub fn default_tor_control_addr() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_TOR_CONTROL_PORT)
}

/// Validates that a Tor ControlPort endpoint resolves to a literal loopback IP (`127.0.0.1` /
/// `127.0.0.0/8` or `::1`) unless `allow_remote` is explicitly enabled, preventing cleartext
/// ControlPort passwords and onion private keys from traversing untrusted networks.
pub fn validate_tor_control_addr(addr: SocketAddr, allow_remote: bool) -> Result<(), String> {
    if !allow_remote && !addr.ip().is_loopback() {
        return Err(format!(
            "Tor ControlPort address {addr} is not a loopback address (127.0.0.1 or ::1); \
             refusing to transmit cleartext ControlPort credentials or onion private keys over \
             the network (pass --allow-remote-tor-control or allowremotetorcontrol=1 only over a \
             trusted tunnel)"
        ));
    }
    Ok(())
}

/// Opens an existing path without following symlinks and without blocking on FIFOs/devices
/// (`O_NONBLOCK | O_NOFOLLOW` on Unix), then verifies via `fstat` that the open descriptor is
/// a regular file.
fn open_regular_file_nofollow_nonblock(path: &Path) -> Result<(File, fs::Metadata), String> {
    let lmeta = fs::symlink_metadata(path).map_err(|err| err.to_string())?;
    if lmeta.file_type().is_symlink() {
        return Err(format!(
            "refusing to open symlink {} as regular file",
            path.display()
        ));
    }
    if !lmeta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = unix_nofollow_nonblock_flags();
        if flags != 0 {
            opts.custom_flags(flags);
        }
    }
    let file = opts.open(path).map_err(|err| err.to_string())?;
    let fmeta = file.metadata().map_err(|err| err.to_string())?;
    if !fmeta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok((file, fmeta))
}

#[cfg(unix)]
fn unix_nofollow_nonblock_flags() -> i32 {
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "riscv64",
            target_arch = "riscv32",
            target_arch = "s390x"
        )
    ))]
    {
        0o4000 | 0o400000 // O_NONBLOCK | O_NOFOLLOW
    }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0o4000 | 0o100000 // O_NONBLOCK | O_NOFOLLOW (Linux ARM/AArch64)
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        0x0004 | 0x0100 // O_NONBLOCK | O_NOFOLLOW
    }
    #[cfg(not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "riscv64",
                target_arch = "riscv32",
                target_arch = "s390x",
                target_arch = "aarch64",
                target_arch = "arm"
            )
        ),
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        0
    }
}

/// Reads a Tor ControlPort password from a file with a strict byte bound (`MAX_TOR_PASSWORD_FILE_BYTES`)
/// and zeroization of all intermediate buffers on drop.
pub fn read_tor_password_file(path: &Path) -> Result<Zeroizing<String>, String> {
    let (file, meta) = open_regular_file_nofollow_nonblock(path)
        .map_err(|err| format!("failed to open Tor password file {}: {err}", path.display()))?;
    let mut buf = Zeroizing::new(Vec::with_capacity(
        (meta.len() as usize).min(MAX_TOR_PASSWORD_FILE_BYTES + 1),
    ));
    file.take((MAX_TOR_PASSWORD_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read Tor password file {}: {err}", path.display()))?;
    if buf.len() > MAX_TOR_PASSWORD_FILE_BYTES {
        return Err(format!(
            "Tor password file {} exceeds {MAX_TOR_PASSWORD_FILE_BYTES} bytes",
            path.display()
        ));
    }
    let raw = match String::from_utf8(std::mem::take(&mut *buf)) {
        Ok(s) => Zeroizing::new(s),
        Err(err) => {
            let mut invalid = err.into_bytes();
            invalid.zeroize();
            return Err(format!(
                "Tor password file {} is not valid UTF-8",
                path.display()
            ));
        }
    };
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(format!("Tor password file {} is empty", path.display()));
    }
    if trimmed.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) {
        return Err(format!(
            "Tor password file {} must not contain embedded CR, LF, or NUL characters",
            path.display()
        ));
    }
    Ok(Zeroizing::new(trimmed.to_string()))
}

// ============================================================================
// Pure-Rust FIPS 202 SHA3-256 (Keccak-f[1600])
// ============================================================================

const KECCAK_RC: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

const KECCAK_PILN: [usize; 24] = [
    10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1,
];

const KECCAK_ROTC: [u32; 24] = [
    1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44,
];

fn keccak_f1600(a: &mut [u64; 25]) {
    for &rc in &KECCAK_RC {
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20];
        }
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                a[x + 5 * y] ^= d;
            }
        }
        let mut current = a[1];
        for i in 0..24 {
            let j = KECCAK_PILN[i];
            let tmp = a[j];
            a[j] = current.rotate_left(KECCAK_ROTC[i]);
            current = tmp;
        }
        for y in (0..25).step_by(5) {
            let t = [a[y], a[y + 1], a[y + 2], a[y + 3], a[y + 4]];
            for x in 0..5 {
                a[y + x] = t[x] ^ ((!t[(x + 1) % 5]) & t[(x + 2) % 5]);
            }
        }
        a[0] ^= rc;
    }
}

fn absorb_sha3_256_block(state: &mut [u64; 25], block: &[u8]) {
    let (chunks, _) = block.as_chunks::<8>();
    for (lane, chunk) in state.iter_mut().zip(chunks) {
        *lane ^= u64::from_le_bytes(*chunk);
    }
}

/// Computes the FIPS 202 SHA3-256 digest of `data`.
pub fn sha3_256(data: &[u8]) -> [u8; 32] {
    const RATE: usize = 136;
    let mut state = [0u64; 25];
    let mut offset = 0usize;
    while offset + RATE <= data.len() {
        absorb_sha3_256_block(&mut state, &data[offset..offset + RATE]);
        keccak_f1600(&mut state);
        offset += RATE;
    }
    let mut block = [0u8; RATE];
    let rem = data.len() - offset;
    block[..rem].copy_from_slice(&data[offset..]);
    block[rem] ^= 0x06;
    block[RATE - 1] ^= 0x80;
    absorb_sha3_256_block(&mut state, &block);
    keccak_f1600(&mut state);

    let mut out = [0u8; 32];
    let (chunks, _) = out.as_chunks_mut::<8>();
    for (i, chunk) in chunks.iter_mut().enumerate() {
        *chunk = state[i].to_le_bytes();
    }
    out
}

// ============================================================================
// Tor v3 `.onion` Address Codec (rend-spec-v3 §6)
// ============================================================================

const BASE32_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

fn base32_encode_35(input: &[u8; 35]) -> String {
    let mut out = String::with_capacity(56);
    let (chunks, _) = input.as_chunks::<5>();
    for chunk in chunks {
        let b0 = chunk[0];
        let b1 = chunk[1];
        let b2 = chunk[2];
        let b3 = chunk[3];
        let b4 = chunk[4];
        let indices = [
            b0 >> 3,
            ((b0 & 0x07) << 2) | (b1 >> 6),
            (b1 >> 1) & 0x1f,
            ((b1 & 0x01) << 4) | (b2 >> 4),
            ((b2 & 0x0f) << 1) | (b3 >> 7),
            (b3 >> 2) & 0x1f,
            ((b3 & 0x03) << 3) | (b4 >> 5),
            b4 & 0x1f,
        ];
        for idx in indices {
            out.push(BASE32_ALPHABET[usize::from(idx)] as char);
        }
    }
    out
}

fn base32_decode_56(input: &str) -> Result<[u8; 35], String> {
    let bytes = input.as_bytes();
    if bytes.len() != 56 {
        return Err(format!(
            "invalid Tor v3 service ID length {} (expected 56)",
            bytes.len()
        ));
    }
    let mut vals = [0u8; 56];
    for (i, &b) in bytes.iter().enumerate() {
        vals[i] = match b {
            b'a'..=b'z' => b - b'a',
            b'2'..=b'7' => b - b'2' + 26,
            _ => {
                return Err(
                    "invalid Tor v3 service ID character (expected lowercase base32 a-z, 2-7)"
                        .to_string(),
                );
            }
        };
    }
    let mut out = [0u8; 35];
    let (chunks, _) = vals.as_chunks::<8>();
    for (block_idx, chunk) in chunks.iter().enumerate() {
        let base = block_idx * 5;
        out[base] = (chunk[0] << 3) | (chunk[1] >> 2);
        out[base + 1] = (chunk[1] << 6) | (chunk[2] << 1) | (chunk[3] >> 4);
        out[base + 2] = (chunk[3] << 4) | (chunk[4] >> 1);
        out[base + 3] = (chunk[4] << 7) | (chunk[5] << 2) | (chunk[6] >> 3);
        out[base + 4] = (chunk[6] << 5) | chunk[7];
    }
    Ok(out)
}

/// Computes the 2-byte Tor v3 `.onion` checksum: `SHA3-256(".onion checksum" || pubkey || 0x03)[..2]`.
pub fn tor_v3_checksum(pubkey: &[u8; 32]) -> [u8; 2] {
    let mut preimage = [0u8; 15 + 32 + 1];
    preimage[..15].copy_from_slice(ONION_V3_CHECKSUM_PREFIX);
    preimage[15..47].copy_from_slice(pubkey);
    preimage[47] = ONION_V3_VERSION;
    let digest = sha3_256(&preimage);
    [digest[0], digest[1]]
}

/// Encodes a 32-byte Ed25519 public key into a 56-character lowercase Tor v3 service ID.
pub fn tor_v3_pubkey_to_service_id(pubkey: &[u8; 32]) -> String {
    let checksum = tor_v3_checksum(pubkey);
    let mut raw = [0u8; 35];
    raw[..32].copy_from_slice(pubkey);
    raw[32] = checksum[0];
    raw[33] = checksum[1];
    raw[34] = ONION_V3_VERSION;
    base32_encode_35(&raw)
}

/// Encodes a 32-byte Ed25519 public key into a canonical Tor v3 hostname (`<56-base32>.onion`).
pub fn tor_v3_pubkey_to_onion(pubkey: &[u8; 32]) -> String {
    format!("{}.onion", tor_v3_pubkey_to_service_id(pubkey))
}

/// Decodes and cryptographically validates a 56-character Tor v3 service ID (verifying version
/// byte `0x03` and 2-byte SHA3-256 checksum), returning the underlying 32-byte Ed25519 pubkey.
pub fn tor_v3_service_id_to_pubkey(service_id: &str) -> Result<[u8; 32], String> {
    let raw = base32_decode_56(service_id)?;
    if raw[34] != ONION_V3_VERSION {
        return Err(format!(
            "unsupported Tor onion version 0x{:02x} (expected 0x03)",
            raw[34]
        ));
    }
    let mut pubkey = [0u8; 32];
    pubkey.copy_from_slice(&raw[..32]);
    let expected = tor_v3_checksum(&pubkey);
    if raw[32] != expected[0] || raw[33] != expected[1] {
        return Err("invalid Tor v3 .onion checksum".to_string());
    }
    Ok(pubkey)
}

/// Decodes and validates a Tor v3 `.onion` hostname (`<56-base32>.onion`) into its 32-byte
/// Ed25519 public key.
pub fn onion_v3_host_to_pubkey(host: &str) -> Result<[u8; 32], String> {
    let service_id = host
        .strip_suffix(".onion")
        .ok_or_else(|| "Tor v3 hostname must end with '.onion'".to_string())?;
    tor_v3_service_id_to_pubkey(service_id)
}

// ============================================================================
// Pure-Rust HMAC-SHA256 + Constant-Time Equality
// ============================================================================

pub(crate) fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let mut hashed = sha256(key);
        key_block[..32].copy_from_slice(&hashed);
        hashed.zeroize();
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(data);
    let mut inner_hash = sha256(&inner);

    let mut outer = [0u8; 96];
    outer[..64].copy_from_slice(&opad);
    outer[64..].copy_from_slice(&inner_hash);
    let mac = sha256(&outer);

    key_block.zeroize();
    ipad.zeroize();
    opad.zeroize();
    inner.zeroize();
    inner_hash.zeroize();
    outer.zeroize();

    mac
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn encode_hex_upper(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_32(hex: &str) -> Result<[u8; 32], String> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err(format!("expected 64 hex chars, got {}", bytes.len()));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte 0x{b:02x}")),
    }
}

// ============================================================================
// Tor ControlPort Client & Hidden Service Manager
// ============================================================================

/// Authentication options for connecting to Tor ControlPort.
#[derive(Clone, Default)]
pub struct TorControlAuth {
    pub password: Option<Zeroizing<String>>,
    pub cookie_file: Option<PathBuf>,
    /// Opt-in flag allowing unauthenticated `NULL` Tor ControlPort auth (default: `false`).
    pub allow_null_auth: bool,
}

impl fmt::Debug for TorControlAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TorControlAuth")
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("cookie_file", &self.cookie_file)
            .field("allow_null_auth", &self.allow_null_auth)
            .finish()
    }
}

/// Parsed response to `PROTOCOLINFO 1`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProtocolInfo {
    pub methods: Vec<String>,
    pub cookie_file: Option<PathBuf>,
    pub tor_version: Option<String>,
}

/// Active local Tor v3 hidden service identity registered via `ADD_ONION`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalOnionEndpoint {
    pub service_id: String,
    pub host: String,
    pub port: u16,
    pub pubkey: [u8; 32],
}

impl LocalOnionEndpoint {
    pub fn from_service_id(service_id: String, port: u16) -> Result<Self, String> {
        if port == 0 {
            return Err("Tor hidden service port must be non-zero".to_string());
        }
        let pubkey = tor_v3_service_id_to_pubkey(&service_id)?;
        let host = format!("{service_id}.onion");
        Ok(Self {
            service_id,
            host,
            port,
            pubkey,
        })
    }

    pub fn display_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Returns a fixed masked representation (`<redacted>.onion:<port>`) containing zero characters
    /// of the hidden service ID, safe for unauthenticated log buffers and `/logs` endpoints so
    /// clearnet hosts cannot be correlated against gossiped `.onion` addresses.
    pub fn redacted_display_addr(&self) -> String {
        redact_onion_addr(&self.display_addr())
    }
}

/// Thread-safe handle to the node's live Tor v3 hidden service endpoint so ControlPort
/// reconnects that mint a fresh ephemeral `.onion` immediately refresh inbound and outbound
/// advertisements instead of keeping a stale address.
#[derive(Clone, Debug)]
pub struct SharedLocalOnionEndpoint {
    inner: Arc<RwLock<LocalOnionEndpoint>>,
}

impl SharedLocalOnionEndpoint {
    pub fn new(endpoint: LocalOnionEndpoint) -> Self {
        Self {
            inner: Arc::new(RwLock::new(endpoint)),
        }
    }

    pub fn get(&self) -> LocalOnionEndpoint {
        self.inner
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    pub fn set(&self, endpoint: LocalOnionEndpoint) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = endpoint;
    }
}

/// Replaces any Tor v3 `.onion[:port]` hostname with a fixed zero-fingerprint mask
/// (`<redacted>.onion[:port]`) so logs never leak linkable host characters.
pub fn redact_onion_addr(addr: &str) -> String {
    let trimmed = addr.trim();
    match trimmed.rfind(".onion") {
        Some(split) => format!("<redacted>{}", &trimmed[split..]),
        None => "<redacted>.onion".to_string(),
    }
}

/// Configuration for automatic Tor v3 hidden service creation (`--tor-listen`).
#[derive(Clone, Debug)]
pub struct TorHiddenServiceConfig {
    pub control_addr: SocketAddr,
    pub auth: TorControlAuth,
    pub virtual_port: u16,
    pub local_port: u16,
    /// When `Some`, persists and reloads `ED25519-V3:...` atomically with mode `0600`.
    /// When `None`, runs an ephemeral hidden service without writing key material to disk.
    pub key_path: Option<PathBuf>,
    pub io_timeout: Duration,
    /// Explicitly permits non-loopback Tor ControlPort addresses (default: `false`).
    pub allow_remote_control: bool,
    /// Keepalive probe interval (`GETINFO version`) for detecting Tor daemon restarts.
    pub keepalive_interval: Duration,
    /// Initial backoff before attempting ControlPort reconnect.
    pub reconnect_initial_backoff: Duration,
}

impl TorHiddenServiceConfig {
    pub fn new(
        control_addr: SocketAddr,
        auth: TorControlAuth,
        virtual_port: u16,
        local_port: u16,
        key_path: Option<PathBuf>,
    ) -> Self {
        Self {
            control_addr,
            auth,
            virtual_port,
            local_port,
            key_path,
            io_timeout: DEFAULT_CONTROL_IO_TIMEOUT,
            allow_remote_control: false,
            keepalive_interval: KEEPALIVE_INTERVAL,
            reconnect_initial_backoff: RECONNECT_INITIAL_BACKOFF,
        }
    }
}

#[derive(Debug)]
struct ControlReply {
    status: u16,
    lines: Vec<String>,
}

/// Async RFC-style line protocol client for Tor ControlPort (`control-spec.txt`).
pub struct TorControlClient {
    reader: BufReader<TcpStream>,
    addr: SocketAddr,
    io_timeout: Duration,
}

impl TorControlClient {
    #[cfg(test)]
    pub async fn connect(addr: SocketAddr, io_timeout: Duration) -> Result<Self, String> {
        Self::connect_with_policy(addr, io_timeout, false).await
    }

    pub async fn connect_with_policy(
        addr: SocketAddr,
        io_timeout: Duration,
        allow_remote: bool,
    ) -> Result<Self, String> {
        validate_tor_control_addr(addr, allow_remote)?;
        let deadline = Instant::now() + io_timeout;
        let stream = timeout_at(deadline, TcpStream::connect(addr))
            .await
            .map_err(|_| format!("Tor ControlPort {addr} connect timed out"))?
            .map_err(|err| format!("failed to connect to Tor ControlPort {addr}: {err}"))?;
        let _ = stream.set_nodelay(true);
        Ok(Self {
            reader: BufReader::new(stream),
            addr,
            io_timeout,
        })
    }

    async fn read_line_bounded(&mut self, deadline: Instant) -> Result<String, String> {
        let mut buf: Vec<u8> = Vec::with_capacity(128);
        loop {
            let chunk_res = timeout_at(deadline, self.reader.fill_buf())
                .await
                .map_err(|_| format!("Tor ControlPort {} read timed out", self.addr))?
                .map_err(|err| format!("Tor ControlPort {} read failed: {err}", self.addr))?;
            if chunk_res.is_empty() {
                return Err(format!("Tor ControlPort {} closed connection", self.addr));
            }
            if let Some(nl_pos) = chunk_res.iter().position(|&b| b == b'\n') {
                let take = nl_pos + 1;
                if buf.len() + take > MAX_CONTROL_LINE_BYTES {
                    return Err(format!(
                        "Tor ControlPort {} line exceeded {MAX_CONTROL_LINE_BYTES} bytes",
                        self.addr
                    ));
                }
                buf.extend_from_slice(&chunk_res[..take]);
                self.reader.consume(take);
                break;
            }
            let avail = chunk_res.len();
            if buf.len() + avail > MAX_CONTROL_LINE_BYTES {
                return Err(format!(
                    "Tor ControlPort {} line exceeded {MAX_CONTROL_LINE_BYTES} bytes",
                    self.addr
                ));
            }
            buf.extend_from_slice(chunk_res);
            self.reader.consume(avail);
        }
        while matches!(buf.last(), Some(b'\n' | b'\r')) {
            buf.pop();
        }
        String::from_utf8(buf).map_err(|_| {
            format!(
                "Tor ControlPort {} returned non-UTF-8 control line",
                self.addr
            )
        })
    }

    async fn read_reply(&mut self, deadline: Instant) -> Result<ControlReply, String> {
        for _ in 0..=MAX_SKIPPED_ASYNC_EVENTS {
            let mut status: Option<u16> = None;
            let mut lines: Vec<String> = Vec::new();
            let mut total_bytes: usize = 0;

            loop {
                if lines.len() >= MAX_CONTROL_REPLY_LINES {
                    return Err(format!(
                        "Tor ControlPort {} reply exceeded {MAX_CONTROL_REPLY_LINES} lines",
                        self.addr
                    ));
                }
                let line = self.read_line_bounded(deadline).await?;
                total_bytes = total_bytes.saturating_add(line.len());
                if total_bytes > MAX_CONTROL_REPLY_BYTES {
                    return Err(format!(
                        "Tor ControlPort {} reply exceeded {MAX_CONTROL_REPLY_BYTES} bytes",
                        self.addr
                    ));
                }
                if line.len() < 4 || !line.as_bytes()[..3].iter().all(|b| b.is_ascii_digit()) {
                    return Err(format!(
                        "Tor ControlPort {} returned malformed reply line",
                        self.addr
                    ));
                }
                let code: u16 = line[..3]
                    .parse()
                    .map_err(|_| "invalid Tor ControlPort status code".to_string())?;
                if let Some(prev) = status {
                    if prev != code {
                        return Err(format!(
                            "Tor ControlPort {} mixed reply status codes {prev} and {code}",
                            self.addr
                        ));
                    }
                } else {
                    status = Some(code);
                }

                let sep = line.as_bytes()[3];
                let body = line[4..].to_string();
                match sep {
                    b' ' => {
                        lines.push(body);
                        break;
                    }
                    b'-' => {
                        lines.push(body);
                    }
                    b'+' => {
                        lines.push(body);
                        loop {
                            if lines.len() >= MAX_CONTROL_REPLY_LINES {
                                return Err(format!(
                                    "Tor ControlPort {} data reply exceeded line cap",
                                    self.addr
                                ));
                            }
                            let data_line = self.read_line_bounded(deadline).await?;
                            total_bytes = total_bytes.saturating_add(data_line.len());
                            if total_bytes > MAX_CONTROL_REPLY_BYTES {
                                return Err(format!(
                                    "Tor ControlPort {} data reply exceeded byte cap",
                                    self.addr
                                ));
                            }
                            if data_line == "." {
                                break;
                            }
                            let unstuffed = data_line
                                .strip_prefix("..")
                                .map(|rest| format!(".{rest}"))
                                .unwrap_or(data_line);
                            lines.push(unstuffed);
                        }
                    }
                    other => {
                        return Err(format!(
                            "Tor ControlPort {} returned unexpected reply separator 0x{other:02x}",
                            self.addr
                        ));
                    }
                }
            }

            let final_status = status.unwrap_or(0);
            if final_status == 650 {
                // Skip unsolicited asynchronous Tor events and read the command reply.
                continue;
            }
            return Ok(ControlReply {
                status: final_status,
                lines,
            });
        }
        Err(format!(
            "Tor ControlPort {} flooded unsolicited 650 events",
            self.addr
        ))
    }

    async fn send_command_bytes(&mut self, cmd: &[u8]) -> Result<ControlReply, String> {
        let deadline = Instant::now() + self.io_timeout;
        timeout_at(deadline, async {
            let stream = self.reader.get_mut();
            stream.write_all(cmd).await?;
            stream.write_all(b"\r\n").await?;
            stream.flush().await
        })
        .await
        .map_err(|_| format!("Tor ControlPort {} write timed out", self.addr))?
        .map_err(|err| format!("Tor ControlPort {} write failed: {err}", self.addr))?;

        self.read_reply(deadline).await
    }

    async fn send_command(&mut self, cmd: &str) -> Result<ControlReply, String> {
        self.send_command_bytes(cmd.as_bytes()).await
    }

    /// Queries `PROTOCOLINFO 1` to discover supported authentication methods and cookie path.
    pub async fn protocol_info(&mut self) -> Result<ProtocolInfo, String> {
        let reply = self.send_command("PROTOCOLINFO 1").await?;
        if reply.status != 250 {
            return Err(format!(
                "Tor ControlPort PROTOCOLINFO failed (status {}): {}",
                reply.status,
                reply.lines.join("; ")
            ));
        }
        parse_protocolinfo_reply(&reply.lines)
    }

    /// Authenticates this ControlPort session using `HASHEDPASSWORD`, `SAFECOOKIE`, or opt-in `NULL`.
    pub async fn authenticate(
        &mut self,
        info: &ProtocolInfo,
        auth: &TorControlAuth,
    ) -> Result<(), String> {
        let supports = |method: &str| info.methods.iter().any(|m| m.eq_ignore_ascii_case(method));

        if let Some(password) = auth.password.as_deref() {
            if !supports("HASHEDPASSWORD") {
                return Err(format!(
                    "Tor ControlPort does not advertise HASHEDPASSWORD authentication (supported: {})",
                    info.methods.join(", ")
                ));
            }
            return self.authenticate_password(password).await;
        }

        if let Some(cookie_path) = auth.cookie_file.as_deref() {
            if !supports("SAFECOOKIE") {
                return Err(format!(
                    "Tor ControlPort does not advertise SAFECOOKIE authentication (supported: {}); refusing insecure legacy COOKIE auth",
                    info.methods.join(", ")
                ));
            }
            return self.authenticate_safecookie(cookie_path).await;
        }

        if supports("SAFECOOKIE") {
            if let Some(cookie_path) = info.cookie_file.as_deref() {
                match read_tor_cookie_file(cookie_path) {
                    Ok(cookie) => return self.authenticate_safecookie_bytes(cookie).await,
                    Err(cookie_err) => {
                        if auth.allow_null_auth && supports("NULL") {
                            return self.authenticate_null().await;
                        }
                        return Err(format!(
                            "Tor ControlPort requires SAFECOOKIE auth but failed to read {}: {cookie_err}. \
                             Ensure your user can read the Tor cookie file (or pass --tor-cookie / --tor-password-file).",
                            cookie_path.display()
                        ));
                    }
                }
            }
        }

        if supports("NULL") {
            if auth.allow_null_auth {
                return self.authenticate_null().await;
            }
            return Err(
                "Tor ControlPort only offered unauthenticated NULL authentication; refusing by default. \
                 Enable CookieAuthentication 1 (SAFECOOKIE) or HashedControlPassword in torrc (with --tor-password-file), \
                 or explicitly opt in with --tor-allow-null-auth (torallownullauth=1)."
                    .to_string(),
            );
        }

        if supports("HASHEDPASSWORD") {
            return Err(
                "Tor ControlPort requires password authentication; pass --tor-password-file (or set torpasswordfile= in flux.conf)"
                    .to_string(),
            );
        }

        Err(format!(
            "No supported Tor ControlPort authentication method available (Tor advertised: {})",
            info.methods.join(", ")
        ))
    }

    async fn authenticate_null(&mut self) -> Result<(), String> {
        let reply = self.send_command("AUTHENTICATE").await?;
        if reply.status != 250 {
            return Err(format!(
                "Tor ControlPort NULL authentication rejected (status {}): {}",
                reply.status,
                reply.lines.join("; ")
            ));
        }
        Ok(())
    }

    async fn authenticate_password(&mut self, password: &str) -> Result<(), String> {
        let mut escaped = escape_tor_quoted_string(password)?;
        let mut cmd = format!("AUTHENTICATE \"{escaped}\"");
        escaped.zeroize();
        let reply = self.send_command_bytes(cmd.as_bytes()).await;
        cmd.zeroize();
        let reply = reply?;
        if reply.status != 250 {
            return Err(format!(
                "Tor ControlPort HASHEDPASSWORD authentication rejected (status {}): {}",
                reply.status,
                reply.lines.join("; ")
            ));
        }
        Ok(())
    }

    async fn authenticate_safecookie(&mut self, cookie_path: &Path) -> Result<(), String> {
        let cookie = read_tor_cookie_file(cookie_path).map_err(|err| {
            format!(
                "failed to read Tor auth cookie {}: {err}",
                cookie_path.display()
            )
        })?;
        self.authenticate_safecookie_bytes(cookie).await
    }

    async fn authenticate_safecookie_bytes(
        &mut self,
        cookie: Zeroizing<[u8; 32]>,
    ) -> Result<(), String> {
        let mut client_nonce = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut client_nonce);
        let challenge_cmd = format!(
            "AUTHCHALLENGE SAFECOOKIE {}",
            encode_hex_upper(&client_nonce)
        );
        let challenge_reply = self.send_command(&challenge_cmd).await?;
        if challenge_reply.status != 250 {
            return Err(format!(
                "Tor ControlPort AUTHCHALLENGE SAFECOOKIE failed (status {}): {}",
                challenge_reply.status,
                challenge_reply.lines.join("; ")
            ));
        }

        let (server_hash, server_nonce) = parse_authchallenge_reply(&challenge_reply.lines)?;
        let mut transcript = [0u8; 96];
        transcript[..32].copy_from_slice(&cookie[..]);
        transcript[32..64].copy_from_slice(&client_nonce);
        transcript[64..96].copy_from_slice(&server_nonce);

        let mut expected_server_hash = hmac_sha256(TOR_SAFECOOKIE_SERVER_KEY, &transcript);
        let verified = ct_eq(&server_hash, &expected_server_hash);
        expected_server_hash.zeroize();
        if !verified {
            transcript.zeroize();
            return Err(
                "Tor ControlPort SAFECOOKIE server HMAC verification failed (refusing to authenticate)"
                    .to_string(),
            );
        }

        let mut client_hash = hmac_sha256(TOR_SAFECOOKIE_CLIENT_KEY, &transcript);
        transcript.zeroize();
        let mut auth_cmd = format!("AUTHENTICATE {}", encode_hex_upper(&client_hash));
        client_hash.zeroize();

        let auth_reply = self.send_command_bytes(auth_cmd.as_bytes()).await;
        auth_cmd.zeroize();
        let auth_reply = auth_reply?;
        if auth_reply.status != 250 {
            return Err(format!(
                "Tor ControlPort SAFECOOKIE authentication rejected (status {}): {}",
                auth_reply.status,
                auth_reply.lines.join("; ")
            ));
        }
        Ok(())
    }

    /// Creates or re-attaches a Tor v3 hidden service forwarding `virtual_port` ->
    /// `127.0.0.1:<local_port>`.
    pub async fn add_onion(
        &mut self,
        existing_key: Option<&str>,
        virtual_port: u16,
        local_port: u16,
        discard_pk: bool,
    ) -> Result<(LocalOnionEndpoint, Option<Zeroizing<String>>), String> {
        if virtual_port == 0 || local_port == 0 {
            return Err("ADD_ONION virtual and local ports must be non-zero".to_string());
        }
        let mut cmd = if let Some(key) = existing_key {
            validate_ed25519_v3_key_blob(key)?;
            format!("ADD_ONION {key} Port={virtual_port},127.0.0.1:{local_port}")
        } else if discard_pk {
            format!(
                "ADD_ONION NEW:ED25519-V3 Flags=DiscardPK Port={virtual_port},127.0.0.1:{local_port}"
            )
        } else {
            format!("ADD_ONION NEW:ED25519-V3 Port={virtual_port},127.0.0.1:{local_port}")
        };

        let reply = self.send_command_bytes(cmd.as_bytes()).await;
        cmd.zeroize();
        let mut reply = reply?;
        if reply.status != 250 {
            let status = reply.status;
            let detail = reply.lines.join("; ");
            for line in &mut reply.lines {
                line.zeroize();
            }
            return Err(format!(
                "Tor ControlPort ADD_ONION failed (status {status}): {detail}"
            ));
        }

        let parsed = parse_add_onion_reply(&reply.lines);
        for line in &mut reply.lines {
            line.zeroize();
        }
        let (service_id, private_key) = parsed?;
        let endpoint = LocalOnionEndpoint::from_service_id(service_id, virtual_port)?;
        Ok((endpoint, private_key))
    }

    /// Best-effort tear-down of an active `ADD_ONION` service.
    pub async fn del_onion(&mut self, service_id: &str) -> Result<(), String> {
        tor_v3_service_id_to_pubkey(service_id)?;
        let reply = self
            .send_command(&format!("DEL_ONION {service_id}"))
            .await?;
        if reply.status != 250 {
            return Err(format!(
                "Tor ControlPort DEL_ONION failed (status {}): {}",
                reply.status,
                reply.lines.join("; ")
            ));
        }
        Ok(())
    }

    /// Lightweight keepalive probe (`GETINFO version`) to detect Tor daemon restarts.
    pub async fn ping(&mut self) -> Result<(), String> {
        let reply = self.send_command("GETINFO version").await?;
        if reply.status != 250 {
            return Err(format!(
                "Tor ControlPort keepalive failed (status {}): {}",
                reply.status,
                reply.lines.join("; ")
            ));
        }
        Ok(())
    }
}

fn read_tor_cookie_file(path: &Path) -> Result<Zeroizing<[u8; 32]>, String> {
    let (file, meta) = open_regular_file_nofollow_nonblock(path)?;
    if meta.len() != 32 {
        return Err(format!(
            "invalid Tor cookie length {} bytes (expected 32)",
            meta.len()
        ));
    }
    let mut buf = Zeroizing::new(Vec::with_capacity(33));
    file.take(33)
        .read_to_end(&mut buf)
        .map_err(|err| err.to_string())?;
    if buf.len() != 32 {
        return Err(format!(
            "invalid Tor cookie length {} bytes (expected 32)",
            buf.len()
        ));
    }
    let mut cookie = Zeroizing::new([0u8; 32]);
    cookie.copy_from_slice(&buf);
    Ok(cookie)
}

fn validate_ed25519_v3_key_blob(raw: &str) -> Result<(), String> {
    let payload = raw.strip_prefix(ONION_V3_KEY_PREFIX).ok_or_else(|| {
        format!("invalid Tor v3 private key: expected '{ONION_V3_KEY_PREFIX}' prefix")
    })?;
    if payload.is_empty() || payload.len() > 256 {
        return Err("invalid Tor v3 private key length".to_string());
    }
    if !payload
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err("invalid base64 characters in Tor v3 private key".to_string());
    }
    let decoded = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|err| format!("invalid base64 in Tor v3 private key: {err}"))?,
    );
    if decoded.is_empty() {
        return Err("empty decoded Tor v3 private key".to_string());
    }
    Ok(())
}

fn read_persisted_onion_key(path: &Path) -> Result<Option<Zeroizing<String>>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to read Tor private key through symlink {}",
                    path.display()
                ));
            }
            if !meta.file_type().is_file() {
                return Err(format!(
                    "Tor private key path {} is not a regular file",
                    path.display()
                ));
            }
            if meta.len() > MAX_PERSISTED_KEY_FILE_BYTES as u64 {
                return Err(format!(
                    "Tor private key file {} exceeds {} bytes",
                    path.display(),
                    MAX_PERSISTED_KEY_FILE_BYTES
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "failed to stat Tor private key {}: {err}",
                path.display()
            ));
        }
    }

    let raw = Zeroizing::new(
        fs::read_to_string(path)
            .map_err(|err| format!("failed to read Tor private key {}: {err}", path.display()))?,
    );
    let trimmed = Zeroizing::new(raw.trim().to_string());
    validate_ed25519_v3_key_blob(&trimmed)?;
    Ok(Some(trimmed))
}

fn escape_tor_quoted_string(raw: &str) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\r' | '\n' | '\0' => {
                return Err("Tor ControlPort password must not contain CR, LF, or NUL".to_string());
            }
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    Ok(out)
}

fn parse_quoted_string(input: &str) -> Result<(String, &str), String> {
    let rest = input
        .strip_prefix('"')
        .ok_or_else(|| "expected quoted string".to_string())?;
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(rest.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let s = String::from_utf8(out)
                    .map_err(|_| "invalid UTF-8 in Tor quoted string".to_string())?;
                return Ok((s, &rest[i + 1..]));
            }
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return Err("unterminated escape in Tor quoted string".to_string());
                }
                match bytes[i] {
                    b'\\' => {
                        out.push(b'\\');
                        i += 1;
                    }
                    b'"' => {
                        out.push(b'"');
                        i += 1;
                    }
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'0'..=b'7' => {
                        let mut val: u16 = u16::from(bytes[i] - b'0');
                        i += 1;
                        for _ in 0..2 {
                            if i < bytes.len() && matches!(bytes[i], b'0'..=b'7') {
                                val = val * 8 + u16::from(bytes[i] - b'0');
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        if val > 255 {
                            return Err(
                                "octal escape out of range in Tor quoted string".to_string()
                            );
                        }
                        out.push(val as u8);
                    }
                    other => {
                        out.push(other);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Err("unterminated Tor quoted string".to_string())
}

fn parse_protocolinfo_reply(lines: &[String]) -> Result<ProtocolInfo, String> {
    let mut methods = Vec::new();
    let mut cookie_file = None;
    let mut tor_version = None;
    let mut saw_auth = false;

    for line in lines {
        if let Some(rest) = line.strip_prefix("AUTH ") {
            saw_auth = true;
            let mut cursor = rest.trim();
            while !cursor.is_empty() {
                if let Some(after_methods) = cursor.strip_prefix("METHODS=") {
                    let end = after_methods
                        .find(char::is_whitespace)
                        .unwrap_or(after_methods.len());
                    let list = &after_methods[..end];
                    for method in list.split(',') {
                        let m = method.trim();
                        if !m.is_empty() {
                            methods.push(m.to_string());
                        }
                    }
                    cursor = after_methods[end..].trim_start();
                } else if let Some(after_cookie) = cursor.strip_prefix("COOKIEFILE=") {
                    let (parsed, remaining) = parse_quoted_string(after_cookie)?;
                    if !parsed.is_empty() {
                        cookie_file = Some(PathBuf::from(parsed));
                    }
                    cursor = remaining.trim_start();
                } else {
                    let end = cursor.find(char::is_whitespace).unwrap_or(cursor.len());
                    cursor = cursor[end..].trim_start();
                }
            }
        } else if let Some(rest) = line.strip_prefix("VERSION ") {
            if let Some(after_tor) = rest.trim().strip_prefix("Tor=") {
                if let Ok((ver, _)) = parse_quoted_string(after_tor) {
                    tor_version = Some(ver);
                }
            }
        }
    }

    if !saw_auth {
        return Err("Tor ControlPort PROTOCOLINFO reply missing AUTH line".to_string());
    }
    Ok(ProtocolInfo {
        methods,
        cookie_file,
        tor_version,
    })
}

fn parse_authchallenge_reply(lines: &[String]) -> Result<([u8; 32], [u8; 32]), String> {
    for line in lines {
        if let Some(rest) = line.strip_prefix("AUTHCHALLENGE ") {
            let mut server_hash = None;
            let mut server_nonce = None;
            for token in rest.split_whitespace() {
                if let Some(hex) = token.strip_prefix("SERVERHASH=") {
                    server_hash =
                        Some(decode_hex_32(hex).map_err(|err| {
                            format!("invalid Tor AUTHCHALLENGE SERVERHASH: {err}")
                        })?);
                } else if let Some(hex) = token.strip_prefix("SERVERNONCE=") {
                    server_nonce =
                        Some(decode_hex_32(hex).map_err(|err| {
                            format!("invalid Tor AUTHCHALLENGE SERVERNONCE: {err}")
                        })?);
                }
            }
            if let (Some(h), Some(n)) = (server_hash, server_nonce) {
                return Ok((h, n));
            }
        }
    }
    Err("Tor ControlPort AUTHCHALLENGE reply missing SERVERHASH or SERVERNONCE".to_string())
}

fn parse_add_onion_reply(lines: &[String]) -> Result<(String, Option<Zeroizing<String>>), String> {
    let mut service_id: Option<String> = None;
    let mut private_key: Option<Zeroizing<String>> = None;

    for line in lines {
        if let Some(id) = line.strip_prefix("ServiceID=") {
            service_id = Some(id.trim().to_string());
        } else if let Some(pk) = line.strip_prefix("PrivateKey=") {
            let blob = Zeroizing::new(pk.trim().to_string());
            validate_ed25519_v3_key_blob(&blob)?;
            private_key = Some(blob);
        }
    }

    let id = service_id
        .ok_or_else(|| "Tor ControlPort ADD_ONION reply missing ServiceID".to_string())?;
    Ok((id, private_key))
}

/// Connects to Tor ControlPort, authenticates, registers an Ed25519-V3 hidden service
/// (`<virtual_port>` -> `127.0.0.1:<local_port>`), persists the private key atomically with mode
/// `0600` (when `key_path` is set), and spawns a background keepalive/reconnect task that holds
/// the ControlPort socket open until `shutdown` fires.
#[cfg(test)]
pub async fn start_tor_hidden_service(
    cfg: TorHiddenServiceConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<(LocalOnionEndpoint, tokio::task::JoinHandle<()>), String> {
    let (shared, handle) = start_tor_hidden_service_shared(cfg, None, shutdown).await?;
    Ok((shared.get(), handle))
}

/// Same as `start_tor_hidden_service`, returning a live `SharedLocalOnionEndpoint` handle and
/// invoking `on_update` whenever ControlPort reconnect registers a fresh `.onion` endpoint.
pub async fn start_tor_hidden_service_shared(
    cfg: TorHiddenServiceConfig,
    on_update: Option<Arc<dyn Fn(LocalOnionEndpoint) + Send + Sync>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(SharedLocalOnionEndpoint, tokio::task::JoinHandle<()>), String> {
    validate_tor_control_addr(cfg.control_addr, cfg.allow_remote_control)?;

    let existing_key = match cfg.key_path.as_deref() {
        Some(path) => read_persisted_onion_key(path)?,
        None => None,
    };

    let mut client = TorControlClient::connect_with_policy(
        cfg.control_addr,
        cfg.io_timeout,
        cfg.allow_remote_control,
    )
    .await?;
    let info = client.protocol_info().await?;
    client.authenticate(&info, &cfg.auth).await?;

    let discard_initial_pk = cfg.key_path.is_none() && existing_key.is_none();
    let (endpoint, returned_pk) = client
        .add_onion(
            existing_key.as_deref().map(String::as_str),
            cfg.virtual_port,
            cfg.local_port,
            discard_initial_pk,
        )
        .await?;

    let active_key = if existing_key.is_some() {
        existing_key
    } else if let Some(path) = cfg.key_path.as_deref() {
        let pk = returned_pk.ok_or_else(|| {
            "Tor ControlPort ADD_ONION NEW:ED25519-V3 did not return PrivateKey for persistence"
                .to_string()
        })?;
        crate::wallet::write_private_file_atomic(path, pk.as_bytes()).map_err(|err| {
            format!(
                "failed to persist Tor v3 private key to {}: {err}",
                path.display()
            )
        })?;
        Some(pk)
    } else {
        returned_pk
    };

    let shared_endpoint = SharedLocalOnionEndpoint::new(endpoint.clone());
    if let Some(cb) = on_update.as_ref() {
        cb(endpoint.clone());
    }
    let shared_for_task = shared_endpoint.clone();
    let handle = tokio::spawn(async move {
        tor_hidden_service_keepalive_loop(
            client,
            cfg,
            active_key,
            endpoint,
            shared_for_task,
            on_update,
            shutdown,
        )
        .await;
    });

    Ok((shared_endpoint, handle))
}

async fn tor_hidden_service_keepalive_loop(
    mut client: TorControlClient,
    cfg: TorHiddenServiceConfig,
    active_key: Option<Zeroizing<String>>,
    mut endpoint: LocalOnionEndpoint,
    shared_endpoint: SharedLocalOnionEndpoint,
    on_update: Option<Arc<dyn Fn(LocalOnionEndpoint) + Send + Sync>>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                client.del_onion(&endpoint.service_id),
            )
            .await;
            return;
        }

        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        client.del_onion(&endpoint.service_id),
                    )
                    .await;
                    return;
                }
            }
            _ = tokio::time::sleep(cfg.keepalive_interval) => {
                if let Err(err) = client.ping().await {
                    log_warn!(
                        "Tor ControlPort {} connection lost ({err}); re-establishing hidden service {}",
                        cfg.control_addr,
                        endpoint.redacted_display_addr()
                    );
                    let mut backoff = cfg.reconnect_initial_backoff;
                    loop {
                        tokio::select! {
                            changed = shutdown.changed() => {
                                if changed.is_err() || *shutdown.borrow() {
                                    return;
                                }
                            }
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        if *shutdown.borrow() {
                            return;
                        }
                        match reconnect_hidden_service(
                            &cfg,
                            active_key.as_deref().map(String::as_str),
                        )
                        .await
                        {
                            Ok((new_client, new_ep)) => {
                                client = new_client;
                                if new_ep != endpoint {
                                    if active_key.is_some() {
                                        log_warn!(
                                            "Tor hidden service re-registered with changed ID {}; updating advertised local onion endpoint",
                                            new_ep.redacted_display_addr(),
                                        );
                                    } else {
                                        log_info!(
                                            "Re-established ephemeral Tor v3 hidden service {}; updating advertised local onion endpoint",
                                            new_ep.redacted_display_addr(),
                                        );
                                    }
                                    endpoint = new_ep.clone();
                                    shared_endpoint.set(new_ep.clone());
                                    if let Some(cb) = on_update.as_ref() {
                                        cb(new_ep);
                                    }
                                } else {
                                    log_info!(
                                        "Re-established Tor v3 hidden service {}",
                                        new_ep.redacted_display_addr()
                                    );
                                }
                                break;
                            }
                            Err(re_err) => {
                                log_warn!(
                                    "Tor ControlPort reconnect failed ({re_err}); retrying in {}s",
                                    backoff.as_secs()
                                );
                                backoff = backoff.saturating_mul(2).min(RECONNECT_MAX_BACKOFF);
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn reconnect_hidden_service(
    cfg: &TorHiddenServiceConfig,
    active_key: Option<&str>,
) -> Result<(TorControlClient, LocalOnionEndpoint), String> {
    let mut client = TorControlClient::connect_with_policy(
        cfg.control_addr,
        cfg.io_timeout,
        cfg.allow_remote_control,
    )
    .await?;
    let info = client.protocol_info().await?;
    client.authenticate(&info, &cfg.auth).await?;
    let (endpoint, _) = client
        .add_onion(
            active_key,
            cfg.virtual_port,
            cfg.local_port,
            active_key.is_none(),
        )
        .await?;
    Ok((client, endpoint))
}

// ============================================================================
// Isolated OnionAddrBook (Strictly Separate from Clearnet peers.dat)
// ============================================================================

#[derive(Clone, Debug)]
struct OnionPeerEntry {
    pubkey: [u8; 32],
    host: String,
    port: u16,
    services: u64,
    last_seen: u64,
    last_success: u64,
    last_failure: u64,
    attempts: u32,
    failures: u32,
    successes: u32,
    last_seq: u64,
}

impl OnionPeerEntry {
    fn is_healthy_proven(&self, now: u64) -> bool {
        if self.successes == 0 || self.failures >= PROVEN_ONION_DEMOTE_FAILURES {
            return false;
        }
        if self.last_success > 0 && now.saturating_sub(self.last_success) >= PROVEN_ONION_STALE_SECS
        {
            return false;
        }
        true
    }

    fn keep_rank(&self, now: u64) -> (bool, std::cmp::Reverse<u32>, u64, u64, u64) {
        (
            self.is_healthy_proven(now),
            std::cmp::Reverse(self.failures),
            self.last_success,
            self.last_seen,
            self.last_seq,
        )
    }
}

fn salted_onion_bucket(salt: &[u8; 16], pubkey: &[u8; 32]) -> usize {
    let mut input = [0u8; 48];
    input[..16].copy_from_slice(salt);
    input[16..].copy_from_slice(pubkey);
    let digest = sha256(&input);
    (u16::from_le_bytes([digest[0], digest[1]]) as usize) % ONION_EVICTION_BUCKETS
}

struct OnionAddrBookInner {
    entries: HashMap<([u8; 32], u16), OnionPeerEntry>,
    next_seq: u64,
    bucket_salt: [u8; 16],
    outbound_harvest_tokens: f64,
    outbound_harvest_last: std::time::Instant,
}

impl Default for OnionAddrBookInner {
    fn default() -> Self {
        let mut salt = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut salt);
        Self {
            entries: HashMap::new(),
            next_seq: 0,
            bucket_salt: salt,
            outbound_harvest_tokens: ONION_OUTBOUND_HARVEST_BURST,
            outbound_harvest_last: std::time::Instant::now(),
        }
    }
}

impl OnionAddrBookInner {
    fn allow_outbound_harvest(&mut self, requested: usize, now: std::time::Instant) -> usize {
        let elapsed = now
            .saturating_duration_since(self.outbound_harvest_last)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.outbound_harvest_tokens = (self.outbound_harvest_tokens
                + elapsed * ONION_OUTBOUND_HARVEST_RATE_PER_SEC)
                .min(ONION_OUTBOUND_HARVEST_BURST);
            self.outbound_harvest_last = now;
        }
        let avail = self.outbound_harvest_tokens.floor().max(0.0) as usize;
        let allowed = requested.min(avail);
        self.outbound_harvest_tokens = (self.outbound_harvest_tokens - allowed as f64).max(0.0);
        allowed
    }

    fn pick_eviction_victim(&self, now: u64) -> Option<([u8; 32], u16)> {
        let mut rng = rand::thread_rng();

        // 1. Prefer evicting unproven or failure-demoted/stale entries using bucketed +
        //    randomized sampling so attackers cannot deterministically churn specific slots.
        let unproven: Vec<(([u8; 32], u16), &OnionPeerEntry)> = self
            .entries
            .iter()
            .filter(|(_, entry)| !entry.is_healthy_proven(now))
            .map(|(&k, entry)| (k, entry))
            .collect();
        if !unproven.is_empty() {
            if unproven.len() <= ONION_EVICTION_SAMPLE_SIZE {
                return unproven
                    .into_iter()
                    .min_by_key(|(_, entry)| entry.keep_rank(now))
                    .map(|(k, _)| k);
            }
            let mut bucket_counts = [0usize; ONION_EVICTION_BUCKETS];
            for ((pk, _), _) in &unproven {
                bucket_counts[salted_onion_bucket(&self.bucket_salt, pk)] += 1;
            }
            let max_bucket_count = bucket_counts.iter().copied().max().unwrap_or(0);
            let mut pool: Vec<(([u8; 32], u16), &OnionPeerEntry)> = if max_bucket_count >= 2 {
                unproven
                    .iter()
                    .copied()
                    .filter(|((pk, _), _)| {
                        bucket_counts[salted_onion_bucket(&self.bucket_salt, pk)]
                            == max_bucket_count
                    })
                    .collect()
            } else {
                unproven
            };
            pool.shuffle(&mut rng);
            return pool
                .into_iter()
                .take(ONION_EVICTION_SAMPLE_SIZE)
                .min_by_key(|(_, entry)| entry.keep_rank(now))
                .map(|(k, _)| k);
        }

        // 2. If all slots are currently proven, allow evicting a randomly sampled failing proven
        //    entry so dead/captured onion addresses cannot lock all 512 slots permanently.
        let mut failing_proven: Vec<(([u8; 32], u16), &OnionPeerEntry)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.failures > 0)
            .map(|(&k, entry)| (k, entry))
            .collect();
        if !failing_proven.is_empty() {
            failing_proven.shuffle(&mut rng);
            return failing_proven
                .into_iter()
                .take(ONION_EVICTION_SAMPLE_SIZE)
                .min_by_key(|(_, entry)| entry.keep_rank(now))
                .map(|(k, _)| k);
        }

        None
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct OnionPeersFile {
    version: u32,
    peers: Vec<OnionPeersFileEntry>,
}

#[derive(Debug, Deserialize, Serialize)]
struct OnionPeersFileEntry {
    host: String,
    port: u16,
    services: u64,
    last_seen: u64,
    #[serde(default)]
    last_success: u64,
    #[serde(default)]
    last_failure: u64,
    #[serde(default)]
    successes: u32,
    #[serde(default)]
    failures: u32,
}

/// Bounded, deduplicated address book exclusively for validated Tor v3 `.onion` peers learned via
/// BIP 155 `addrv2` (`network_id == 0x04`). Persists strictly to `<data-dir>/onion_peers.dat`
/// when Tor mode is active and NEVER touches clearnet `peers.dat`.
pub struct OnionAddrBook {
    inner: Mutex<OnionAddrBookInner>,
    max_entries: usize,
    revision: AtomicU64,
}

impl Default for OnionAddrBook {
    fn default() -> Self {
        Self::new(MAX_ONION_PEERS)
    }
}

impl OnionAddrBook {
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(OnionAddrBookInner::default()),
            max_entries: max_entries.max(1),
            revision: AtomicU64::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .map(|guard| guard.entries.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    /// Inserts or refreshes a Tor v3 peer by 32-byte Ed25519 pubkey and port.
    /// Returns `true` if a new peer entry was added.
    pub fn insert_pubkey(
        &self,
        pubkey: [u8; 32],
        port: u16,
        services: u64,
        last_seen: u64,
    ) -> bool {
        self.insert_pubkey_at(pubkey, port, services, last_seen, unix_now_secs())
    }

    pub fn insert_pubkey_at(
        &self,
        pubkey: [u8; 32],
        port: u16,
        services: u64,
        last_seen: u64,
        now: u64,
    ) -> bool {
        if port == 0 || pubkey == [0u8; 32] {
            return false;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let clamped_seen = if last_seen == 0 {
            now
        } else {
            last_seen.min(now.saturating_add(600))
        };
        inner.next_seq = inner.next_seq.saturating_add(1);
        let seq = inner.next_seq;
        let key = (pubkey, port);

        if let Some(existing) = inner.entries.get_mut(&key) {
            existing.last_seen = existing.last_seen.max(clamped_seen);
            if services != 0 {
                existing.services = services;
            }
            existing.last_seq = seq;
            return false;
        }

        if inner.entries.len() >= self.max_entries {
            inner
                .entries
                .retain(|_, entry| entry.failures < ONION_HARD_EXPIRE_FAILURES);
        }

        if inner.entries.len() >= self.max_entries {
            match inner.pick_eviction_victim(now) {
                Some(victim_key) => {
                    inner.entries.remove(&victim_key);
                }
                None => {
                    // All retained slots are fresh, zero-failure proven peers; do not let
                    // unproven gossip displace them.
                    return false;
                }
            }
        }

        let host = tor_v3_pubkey_to_onion(&pubkey);
        inner.entries.insert(
            key,
            OnionPeerEntry {
                pubkey,
                host,
                port,
                services,
                last_seen: clamped_seen,
                last_success: 0,
                last_failure: 0,
                attempts: 0,
                failures: 0,
                successes: 0,
                last_seq: seq,
            },
        );
        self.revision.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Validates a `.onion` v3 hostname (including SHA3-256 checksum) and inserts it.
    #[cfg(test)]
    pub fn insert_onion_host(&self, host: &str, port: u16, services: u64, last_seen: u64) -> bool {
        let Ok(pubkey) = onion_v3_host_to_pubkey(host) else {
            return false;
        };
        self.insert_pubkey(pubkey, port, services, last_seen)
    }

    /// Inserts validated BIP 155 Tor v3 entries (capped at `MAX_ONION_ADDRS_PER_PEER` per call),
    /// optionally skipping our own local pubkey.
    pub fn insert_many_addrv2(
        &self,
        entries: &[crate::p2p::TorV3AddrV2],
        exclude_pubkey: Option<[u8; 32]>,
    ) -> usize {
        if entries.is_empty() {
            return 0;
        }
        let mut indices: Vec<usize> = (0..entries.len()).collect();
        if indices.len() > MAX_ONION_ADDRS_PER_PEER {
            indices.shuffle(&mut rand::thread_rng());
            indices.truncate(MAX_ONION_ADDRS_PER_PEER);
        }
        let mut inserted = 0usize;
        for idx in indices {
            let entry = &entries[idx];
            if exclude_pubkey == Some(entry.pubkey) {
                continue;
            }
            if self.insert_pubkey(
                entry.pubkey,
                entry.port,
                entry.services,
                u64::from(entry.time),
            ) {
                inserted += 1;
            }
        }
        inserted
    }

    /// Outbound `.onion` address harvesting with both per-peer batch cap and global token-bucket
    /// throttling so outbound peers cannot flood `onion_peers.dat`.
    pub fn insert_many_addrv2_throttled(
        &self,
        entries: &[crate::p2p::TorV3AddrV2],
        exclude_pubkey: Option<[u8; 32]>,
    ) -> usize {
        if entries.is_empty() {
            return 0;
        }
        let requested = entries.len().min(MAX_ONION_ADDRS_PER_PEER);
        let allowed = match self.inner.lock() {
            Ok(mut inner) => inner.allow_outbound_harvest(requested, std::time::Instant::now()),
            Err(_) => return 0,
        };
        if allowed == 0 {
            return 0;
        }
        let mut indices: Vec<usize> = (0..entries.len()).collect();
        if indices.len() > allowed {
            indices.shuffle(&mut rand::thread_rng());
            indices.truncate(allowed);
        }
        let mut inserted = 0usize;
        for idx in indices {
            let entry = &entries[idx];
            if exclude_pubkey == Some(entry.pubkey) {
                continue;
            }
            if self.insert_pubkey(
                entry.pubkey,
                entry.port,
                entry.services,
                u64::from(entry.time),
            ) {
                inserted += 1;
            }
        }
        inserted
    }

    pub fn record_attempt(&self, host: &str, port: u16) {
        let Ok(pubkey) = onion_v3_host_to_pubkey(host) else {
            return;
        };
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(entry) = inner.entries.get_mut(&(pubkey, port)) {
                entry.attempts = entry.attempts.saturating_add(1);
            }
        }
    }

    pub fn record_success(&self, host: &str, port: u16) {
        self.record_success_at(host, port, unix_now_secs());
    }

    pub fn record_success_at(&self, host: &str, port: u16, now: u64) {
        let Ok(pubkey) = onion_v3_host_to_pubkey(host) else {
            return;
        };
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(entry) = inner.entries.get_mut(&(pubkey, port)) {
                entry.successes = entry.successes.saturating_add(1);
                entry.failures = 0;
                entry.last_success = now;
                entry.last_seen = now;
                self.revision.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn record_failure(&self, host: &str, port: u16) {
        self.record_failure_at(host, port, unix_now_secs());
    }

    pub fn record_failure_at(&self, host: &str, port: u16, now: u64) {
        let Ok(pubkey) = onion_v3_host_to_pubkey(host) else {
            return;
        };
        if let Ok(mut inner) = self.inner.lock() {
            let key = (pubkey, port);
            let mut should_remove = false;
            if let Some(entry) = inner.entries.get_mut(&key) {
                entry.failures = entry.failures.saturating_add(1);
                entry.last_failure = now;
                if entry.failures >= ONION_HARD_EXPIRE_FAILURES {
                    should_remove = true;
                } else if entry.failures >= PROVEN_ONION_DEMOTE_FAILURES {
                    // Demote proven entries after repeated failures so dead/captured
                    // hidden services can be evicted by new peers.
                    entry.successes = 0;
                }
                self.revision.fetch_add(1, Ordering::Relaxed);
            }
            if should_remove {
                inner.entries.remove(&key);
            }
        }
    }

    /// Samples up to `limit` validated `(pubkey, port)` entries for BIP 155 `addrv2` gossip.
    pub fn sample_pubkeys(
        &self,
        limit: usize,
        exclude_pubkey: Option<[u8; 32]>,
    ) -> Vec<([u8; 32], u16)> {
        if limit == 0 {
            return Vec::new();
        }
        let now = unix_now_secs();
        let mut items: Vec<(bool, u32, [u8; 32], u16)> = match self.inner.lock() {
            Ok(inner) => inner
                .entries
                .values()
                .filter(|entry| exclude_pubkey != Some(entry.pubkey))
                .map(|entry| {
                    (
                        entry.is_healthy_proven(now),
                        entry.failures,
                        entry.pubkey,
                        entry.port,
                    )
                })
                .collect(),
            Err(_) => return Vec::new(),
        };
        items.shuffle(&mut rand::thread_rng());
        // Prefer healthy proven peers with fewer failures while keeping randomized tie ordering.
        items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        items.truncate(limit);
        items
            .into_iter()
            .map(|(_, _, pubkey, port)| (pubkey, port))
            .collect()
    }

    /// Samples up to `limit` `(host, port)` endpoints for outbound Tor SOCKS5 dialing.
    pub fn sample_hosts(
        &self,
        limit: usize,
        exclude_pubkey: Option<[u8; 32]>,
    ) -> Vec<(String, u16)> {
        self.sample_pubkeys(limit, exclude_pubkey)
            .into_iter()
            .map(|(pubkey, port)| (tor_v3_pubkey_to_onion(&pubkey), port))
            .collect()
    }

    /// Loads persisted `.onion` peers from `<data-dir>/onion_peers.dat`, re-validating every
    /// Tor v3 SHA3-256 checksum on load.
    pub fn load_file(&self, path: &Path) -> Result<usize, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err.to_string()),
        };
        let file: OnionPeersFile = serde_json::from_slice(&bytes)
            .map_err(|err| format!("invalid {}: {err}", path.display()))?;
        if file.version != ONION_PEERS_VERSION {
            return Err(format!(
                "unsupported {} version {} (expected {})",
                path.display(),
                file.version,
                ONION_PEERS_VERSION
            ));
        }

        let mut loaded = 0usize;
        for entry in file.peers.into_iter().take(self.max_entries) {
            if entry.failures >= ONION_HARD_EXPIRE_FAILURES {
                continue;
            }
            let Ok(pubkey) = onion_v3_host_to_pubkey(&entry.host) else {
                continue;
            };
            if self.insert_pubkey(pubkey, entry.port, entry.services, entry.last_seen) {
                if let Ok(mut inner) = self.inner.lock() {
                    if let Some(stored) = inner.entries.get_mut(&(pubkey, entry.port)) {
                        stored.successes = if entry.failures >= PROVEN_ONION_DEMOTE_FAILURES {
                            0
                        } else {
                            entry.successes
                        };
                        stored.failures = entry.failures;
                        stored.last_success = if entry.last_success > 0 {
                            entry.last_success
                        } else if stored.successes > 0 {
                            entry.last_seen
                        } else {
                            0
                        };
                        stored.last_failure = entry.last_failure;
                    }
                }
                loaded += 1;
            }
        }
        Ok(loaded)
    }

    /// Atomically persists `.onion` peers to `<data-dir>/onion_peers.dat` with mode `0600`.
    pub fn save_file(&self, path: &Path) -> Result<(), String> {
        let mut peers: Vec<OnionPeersFileEntry> = match self.inner.lock() {
            Ok(inner) => inner
                .entries
                .values()
                .map(|entry| OnionPeersFileEntry {
                    host: entry.host.clone(),
                    port: entry.port,
                    services: entry.services,
                    last_seen: entry.last_seen,
                    last_success: entry.last_success,
                    last_failure: entry.last_failure,
                    successes: entry.successes,
                    failures: entry.failures,
                })
                .collect(),
            Err(_) => return Err("onion addr book lock poisoned".to_string()),
        };
        peers.sort_by(|a, b| a.host.cmp(&b.host).then_with(|| a.port.cmp(&b.port)));
        let file = OnionPeersFile {
            version: ONION_PEERS_VERSION,
            peers,
        };
        let json = serde_json::to_vec_pretty(&file).map_err(|err| err.to_string())?;
        crate::wallet::write_private_file_atomic(path, &json).map_err(|err| err.to_string())?;
        Ok(())
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    struct TestTempDir {
        path: PathBuf,
    }

    impl TestTempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("fluxd-tor-test-{tag}-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test tempdir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn hex_lower(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0f) as usize] as char);
        }
        s
    }

    #[test]
    fn sha3_256_matches_nist_fips202_test_vectors() {
        assert_eq!(
            hex_lower(&sha3_256(b"")),
            "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a"
        );
        assert_eq!(
            hex_lower(&sha3_256(b"abc")),
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
        );
        assert_eq!(
            hex_lower(&sha3_256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "41c0dba2a9d6240849100376a8235e2c82e1b9998a999e21db32dd97496d3376"
        );
        // Multi-block NIST CAVP vector: 200 bytes of 0xa3 (> 136-byte SHA3-256 rate).
        let multi_block = [0xa3u8; 200];
        assert_eq!(
            hex_lower(&sha3_256(&multi_block)),
            "79f38adec5c20307a98ef76e8324afbfd46cfd81b22e3973c65fa1bd9de31787"
        );
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vectors() {
        // RFC 4231 Test Case 2: Key = "Jefe", Data = "what do ya want for nothing?"
        assert_eq!(
            hex_lower(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 Test Case 6: Key > 64 bytes (131 bytes of 0xaa)
        let long_key = [0xaau8; 131];
        assert_eq!(
            hex_lower(&hmac_sha256(
                &long_key,
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn tor_v3_onion_pubkey_roundtrip_and_checksum_validation() {
        // Known Tor Project v3 onion address (v3 rend-spec-v3 format verification):
        // DuckDuckGo / Tor Project style well-formed pubkey roundtrip.
        let mut pubkey = [0u8; 32];
        for (i, byte) in pubkey.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(7).wrapping_add(11);
        }
        let service_id = tor_v3_pubkey_to_service_id(&pubkey);
        assert_eq!(service_id.len(), 56);
        assert!(service_id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'2'..=b'7')));
        let host = tor_v3_pubkey_to_onion(&pubkey);
        assert_eq!(host, format!("{service_id}.onion"));
        assert_eq!(
            onion_v3_host_to_pubkey(&host).expect("valid v3 onion"),
            pubkey
        );

        // Verify well-known Tor Project v3 onion address (rend-spec-v3 independent reference vector).
        let torproject_onion = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion";
        let torproject_pk =
            onion_v3_host_to_pubkey(torproject_onion).expect("real Tor v3 onion must validate");
        assert_eq!(
            hex_lower(&torproject_pk),
            "d1b38b83a83b3ed918c5bb69dd444ad56bc8d5835a914de73447474e5f02591b"
        );
        assert_eq!(tor_v3_pubkey_to_onion(&torproject_pk), torproject_onion);

        // Verify checksum bytes match SHA3-256(".onion checksum" || pubkey || 0x03)[..2].
        let decoded = base32_decode_56(&service_id).expect("base32 decode");
        assert_eq!(&decoded[..32], &pubkey);
        assert_eq!(&decoded[32..34], &tor_v3_checksum(&pubkey));
        assert_eq!(decoded[34], 0x03);

        // Flipping any character in the service ID must fail checksum or version verification.
        let mut tampered_bytes = service_id.clone().into_bytes();
        tampered_bytes[0] = if tampered_bytes[0] == b'a' {
            b'b'
        } else {
            b'a'
        };
        let tampered_host = format!("{}.onion", String::from_utf8(tampered_bytes).unwrap());
        assert!(
            onion_v3_host_to_pubkey(&tampered_host).is_err(),
            "tampered Tor v3 checksum must be rejected"
        );

        // All-'a' 56-char string has version 0x00 and invalid checksum -> must be rejected.
        let fake_host = format!("{}.onion", "a".repeat(56));
        assert!(onion_v3_host_to_pubkey(&fake_host).is_err());

        // Missing `.onion` suffix or wrong length must be rejected.
        assert!(onion_v3_host_to_pubkey(&service_id).is_err());
        assert!(tor_v3_service_id_to_pubkey("short").is_err());
    }

    #[tokio::test]
    async fn tor_control_safecookie_add_onion_persists_0600_and_reloads_key() {
        let tmp = TestTempDir::new("safecookie");
        let cookie_path = tmp.path().join("control.authcookie");
        let key_path = tmp.path().join(ONION_KEY_FILE_NAME);
        let cookie_bytes = [0x5au8; 32];
        fs::write(&cookie_path, cookie_bytes).expect("write cookie");

        let pubkey = [0x33u8; 32];
        let expected_service_id = tor_v3_pubkey_to_service_id(&pubkey);
        let generated_pk = format!(
            "{ONION_V3_KEY_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode([0x77u8; 64])
        );

        // Mock Tor ControlPort server handling two sequential sessions:
        // Session 1: NEW:ED25519-V3 (creates + returns PrivateKey)
        // Session 2: ED25519-V3:<blob> (reuses persisted key)
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let control_addr = listener.local_addr().expect("local addr");
        let cookie_path_srv = cookie_path.clone();
        let service_id_srv = expected_service_id.clone();
        let generated_pk_srv = generated_pk.clone();

        let server_task = tokio::spawn(async move {
            let mut seen_add_onion_cmds = Vec::new();
            for session_idx in 0..2 {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let mut line = String::new();

                // 1. PROTOCOLINFO 1
                line.clear();
                reader
                    .read_line(&mut line)
                    .await
                    .expect("read protocolinfo");
                assert_eq!(line.trim(), "PROTOCOLINFO 1");
                let resp = format!(
                    "250-PROTOCOLINFO 1\r\n\
                     250-AUTH METHODS=COOKIE,SAFECOOKIE COOKIEFILE=\"{}\"\r\n\
                     250-VERSION Tor=\"0.4.8.12\"\r\n\
                     250 OK\r\n",
                    cookie_path_srv.display()
                );
                reader.get_mut().write_all(resp.as_bytes()).await.unwrap();

                // 2. AUTHCHALLENGE SAFECOOKIE <client_nonce>
                line.clear();
                reader.read_line(&mut line).await.expect("read challenge");
                let client_nonce_hex = line
                    .trim()
                    .strip_prefix("AUTHCHALLENGE SAFECOOKIE ")
                    .expect("AUTHCHALLENGE prefix");
                let client_nonce = decode_hex_32(client_nonce_hex).expect("client nonce");
                let server_nonce = [0x99u8; 32];
                let mut transcript = [0u8; 96];
                transcript[..32].copy_from_slice(&cookie_bytes);
                transcript[32..64].copy_from_slice(&client_nonce);
                transcript[64..96].copy_from_slice(&server_nonce);
                let server_hash = hmac_sha256(TOR_SAFECOOKIE_SERVER_KEY, &transcript);
                let expected_client_hash = hmac_sha256(TOR_SAFECOOKIE_CLIENT_KEY, &transcript);

                let challenge_resp = format!(
                    "250 AUTHCHALLENGE SERVERHASH={} SERVERNONCE={}\r\n",
                    encode_hex_upper(&server_hash),
                    encode_hex_upper(&server_nonce),
                );
                reader
                    .get_mut()
                    .write_all(challenge_resp.as_bytes())
                    .await
                    .unwrap();

                // 3. AUTHENTICATE <client_hash>
                line.clear();
                reader.read_line(&mut line).await.expect("read auth");
                let client_hash_hex = line
                    .trim()
                    .strip_prefix("AUTHENTICATE ")
                    .expect("AUTHENTICATE prefix");
                let got_client_hash = decode_hex_32(client_hash_hex).expect("client hash");
                assert_eq!(got_client_hash, expected_client_hash);
                reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();

                // 4. ADD_ONION
                line.clear();
                reader.read_line(&mut line).await.expect("read add_onion");
                let add_cmd = line.trim().to_string();
                seen_add_onion_cmds.push(add_cmd.clone());
                if session_idx == 0 {
                    assert_eq!(
                        add_cmd,
                        "ADD_ONION NEW:ED25519-V3 Port=16125,127.0.0.1:16125"
                    );
                    let reply = format!(
                        "250-ServiceID={service_id_srv}\r\n\
                         250-PrivateKey={generated_pk_srv}\r\n\
                         250 OK\r\n"
                    );
                    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                } else {
                    assert_eq!(
                        add_cmd,
                        format!("ADD_ONION {generated_pk_srv} Port=16125,127.0.0.1:16125")
                    );
                    let reply = format!("250-ServiceID={service_id_srv}\r\n250 OK\r\n");
                    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                }

                // 5. Expect DEL_ONION on clean shutdown.
                line.clear();
                let n = reader.read_line(&mut line).await.expect("read del_onion");
                if n > 0 {
                    assert_eq!(line.trim(), format!("DEL_ONION {service_id_srv}"));
                    reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();
                }
            }
            seen_add_onion_cmds
        });

        // Session 1: key file does not exist yet -> creates key & persists with 0600.
        let (shutdown_tx1, shutdown_rx1) = watch::channel(false);
        let cfg1 = TorHiddenServiceConfig::new(
            control_addr,
            TorControlAuth::default(),
            16125,
            16125,
            Some(key_path.clone()),
        );
        let (ep1, handle1) = start_tor_hidden_service(cfg1, shutdown_rx1)
            .await
            .expect("session 1 hidden service");
        assert_eq!(ep1.service_id, expected_service_id);
        assert_eq!(ep1.pubkey, pubkey);
        assert_eq!(
            ep1.display_addr(),
            format!("{expected_service_id}.onion:16125")
        );

        // Verify persisted key file contents and 0600 permissions on Unix.
        let stored_key = fs::read_to_string(&key_path).expect("read persisted key");
        assert_eq!(stored_key, generated_pk);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key_path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "onion private key must have 0600 permissions");
        }

        let _ = shutdown_tx1.send(true);
        handle1.await.expect("handle1 join");

        // Session 2: existing key file -> reloads key and sends ED25519-V3:... directly.
        let (shutdown_tx2, shutdown_rx2) = watch::channel(false);
        let cfg2 = TorHiddenServiceConfig::new(
            control_addr,
            TorControlAuth::default(),
            16125,
            16125,
            Some(key_path.clone()),
        );
        let (ep2, handle2) = start_tor_hidden_service(cfg2, shutdown_rx2)
            .await
            .expect("session 2 hidden service");
        assert_eq!(ep2, ep1);
        let _ = shutdown_tx2.send(true);
        handle2.await.expect("handle2 join");

        let cmds = server_task.await.expect("server join");
        assert_eq!(cmds.len(), 2);
    }

    #[tokio::test]
    async fn tor_control_fails_closed_on_bad_safecookie_hmac_and_supports_null_and_password() {
        // 1. Rogue server returning forged SERVERHASH must fail BEFORE client sends AUTHENTICATE.
        let tmp = TestTempDir::new("safecookie");
        let cookie_path = tmp.path().join("cookie");
        fs::write(&cookie_path, [0x11u8; 32]).expect("write cookie");

        let bad_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let bad_addr = bad_listener.local_addr().expect("addr");
        let bad_cookie = cookie_path.clone();
        let bad_srv = tokio::spawn(async move {
            let (sock, _) = bad_listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let resp = format!(
                "250-PROTOCOLINFO 1\r\n250-AUTH METHODS=SAFECOOKIE COOKIEFILE=\"{}\"\r\n250 OK\r\n",
                bad_cookie.display()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            // Forged all-zero SERVERHASH.
            let forged = format!(
                "250 AUTHCHALLENGE SERVERHASH={} SERVERNONCE={}\r\n",
                encode_hex_upper(&[0u8; 32]),
                encode_hex_upper(&[0x22u8; 32]),
            );
            reader.get_mut().write_all(forged.as_bytes()).await.unwrap();

            // Client must NOT send AUTHENTICATE; it must close immediately.
            line.clear();
            let n = reader.read_line(&mut line).await.unwrap();
            assert_eq!(n, 0, "client leaked AUTHENTICATE after forged SERVERHASH");
        });

        let mut client = TorControlClient::connect(bad_addr, Duration::from_secs(2))
            .await
            .expect("connect");
        let info = client.protocol_info().await.expect("protocolinfo");
        let err = client
            .authenticate(&info, &TorControlAuth::default())
            .await
            .expect_err("forged HMAC must fail closed");
        assert!(err.contains("HMAC"), "unexpected error: {err}");
        drop(client);
        bad_srv.await.expect("bad srv join");

        // 2. HASHEDPASSWORD escapes quotes/backslashes properly and succeeds.
        let pw_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let pw_addr = pw_listener.local_addr().expect("addr");
        let pw_srv = tokio::spawn(async move {
            let (sock, _) = pw_listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            reader
                .get_mut()
                .write_all(b"250-PROTOCOLINFO 1\r\n250-AUTH METHODS=HASHEDPASSWORD\r\n250 OK\r\n")
                .await
                .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), "AUTHENTICATE \"p\\\"a\\\\ss\"");
            reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();
        });
        let mut pw_client = TorControlClient::connect(pw_addr, Duration::from_secs(2))
            .await
            .expect("connect");
        let pw_info = pw_client.protocol_info().await.expect("protocolinfo");
        pw_client
            .authenticate(
                &pw_info,
                &TorControlAuth {
                    password: Some(Zeroizing::new("p\"a\\ss".to_string())),
                    cookie_file: None,
                    allow_null_auth: false,
                },
            )
            .await
            .expect("password auth");
        pw_srv.await.expect("pw srv join");

        // 3. NULL authentication is rejected by default and succeeds only when explicitly opted in.
        let null_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let null_addr = null_listener.local_addr().expect("addr");
        let null_srv = tokio::spawn(async move {
            let (sock, _) = null_listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            reader
                .get_mut()
                .write_all(b"250-PROTOCOLINFO 1\r\n250-AUTH METHODS=NULL\r\n250 OK\r\n")
                .await
                .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), "AUTHENTICATE");
            reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();
        });
        let mut null_client = TorControlClient::connect(null_addr, Duration::from_secs(2))
            .await
            .expect("connect");
        let null_info = null_client.protocol_info().await.expect("protocolinfo");
        let null_default_err = null_client
            .authenticate(&null_info, &TorControlAuth::default())
            .await
            .expect_err("NULL auth must be rejected by default");
        assert!(
            null_default_err.contains("--tor-allow-null-auth"),
            "unexpected NULL rejection error: {null_default_err}"
        );
        null_client
            .authenticate(
                &null_info,
                &TorControlAuth {
                    password: None,
                    cookie_file: None,
                    allow_null_auth: true,
                },
            )
            .await
            .expect("opt-in null auth");
        null_srv.await.expect("null srv join");

        // 4. Server rejecting authentication (515 Bad authentication) fails closed.
        let rej_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let rej_addr = rej_listener.local_addr().expect("addr");
        let rej_srv = tokio::spawn(async move {
            let (sock, _) = rej_listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            reader
                .get_mut()
                .write_all(b"250-PROTOCOLINFO 1\r\n250-AUTH METHODS=HASHEDPASSWORD\r\n250 OK\r\n")
                .await
                .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            reader
                .get_mut()
                .write_all(b"515 Bad authentication\r\n")
                .await
                .unwrap();
        });
        let mut rej_client = TorControlClient::connect(rej_addr, Duration::from_secs(2))
            .await
            .expect("connect");
        let rej_info = rej_client.protocol_info().await.expect("protocolinfo");
        // Missing password when only HASHEDPASSWORD is offered must fail locally without leaking auth.
        assert!(rej_client
            .authenticate(&rej_info, &TorControlAuth::default())
            .await
            .is_err());
        // Wrong password gets rejected with 515.
        let err = rej_client
            .authenticate(
                &rej_info,
                &TorControlAuth {
                    password: Some(Zeroizing::new("wrong".to_string())),
                    cookie_file: None,
                    allow_null_auth: false,
                },
            )
            .await
            .expect_err("515 must fail closed");
        assert!(err.contains("515"), "unexpected error: {err}");
        rej_srv.await.expect("rej srv join");
    }

    #[tokio::test]
    async fn tor_control_loopback_enforcement_rejects_remote_by_default() {
        let loopback_v4: SocketAddr = "127.0.0.1:9051".parse().unwrap();
        let loopback_v6: SocketAddr = "[::1]:9051".parse().unwrap();
        let remote_lan: SocketAddr = "192.168.1.50:9051".parse().unwrap();
        let unspecified: SocketAddr = "0.0.0.0:9051".parse().unwrap();
        let public_v4: SocketAddr = "203.0.113.10:9051".parse().unwrap();

        assert!(validate_tor_control_addr(loopback_v4, false).is_ok());
        assert!(validate_tor_control_addr(loopback_v6, false).is_ok());
        for non_loopback in [remote_lan, unspecified, public_v4] {
            let err = validate_tor_control_addr(non_loopback, false)
                .expect_err("remote Tor ControlPort must fail closed by default");
            assert!(
                err.contains("--allow-remote-tor-control"),
                "expected override hint in error: {err}"
            );
            assert!(
                validate_tor_control_addr(non_loopback, true).is_ok(),
                "explicit override must permit {non_loopback}"
            );
        }

        // TorControlClient::connect must refuse remote endpoints before touching the network.
        let connect_err = match TorControlClient::connect(public_v4, Duration::from_secs(1)).await {
            Ok(_) => panic!("connect must reject non-loopback ControlPort"),
            Err(err) => err,
        };
        assert!(
            connect_err.contains("loopback"),
            "unexpected error: {connect_err}"
        );

        // start_tor_hidden_service must fail closed before connecting when allow_remote_control=false.
        let (_tx, rx) = watch::channel(false);
        let cfg =
            TorHiddenServiceConfig::new(public_v4, TorControlAuth::default(), 16125, 16125, None);
        let start_err = start_tor_hidden_service(cfg, rx)
            .await
            .expect_err("start_tor_hidden_service must reject remote ControlPort by default");
        assert!(start_err.contains("--allow-remote-tor-control"));
    }

    #[tokio::test]
    async fn tor_control_safecookie_failure_does_not_silently_fallback_to_null() {
        let tmp = TestTempDir::new("safecookie-no-null-fallback");
        let missing_cookie = tmp.path().join("does-not-exist.authcookie");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let cookie_for_srv = missing_cookie.clone();
        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let resp = format!(
                "250-PROTOCOLINFO 1\r\n250-AUTH METHODS=SAFECOOKIE,NULL COOKIEFILE=\"{}\"\r\n250 OK\r\n",
                cookie_for_srv.display()
            );
            reader.get_mut().write_all(resp.as_bytes()).await.unwrap();

            // Client should only send AUTHENTICATE after explicit opt-in.
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), "AUTHENTICATE");
            reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();
        });

        let mut client = TorControlClient::connect(addr, Duration::from_secs(2))
            .await
            .expect("connect");
        let info = client.protocol_info().await.expect("protocolinfo");

        let err = client
            .authenticate(&info, &TorControlAuth::default())
            .await
            .expect_err("unreadable SAFECOOKIE must not silently fall back to NULL");
        assert!(err.contains("SAFECOOKIE"), "unexpected error: {err}");

        client
            .authenticate(
                &info,
                &TorControlAuth {
                    password: None,
                    cookie_file: None,
                    allow_null_auth: true,
                },
            )
            .await
            .expect("explicit opt-in NULL fallback succeeds");
        srv.await.expect("srv join");
    }

    #[test]
    fn tor_control_password_file_reads_trims_and_enforces_bounds() {
        let tmp = TestTempDir::new("pw-file");

        let valid_lf = tmp.path().join("pw_lf.txt");
        fs::write(&valid_lf, "s3cr3t-pass!\n").expect("write lf");
        let loaded = read_tor_password_file(&valid_lf).expect("read lf password");
        assert_eq!(&*loaded, "s3cr3t-pass!");

        let valid_crlf = tmp.path().join("pw_crlf.txt");
        fs::write(&valid_crlf, "  spaced pass  \r\n").expect("write crlf");
        let loaded_crlf = read_tor_password_file(&valid_crlf).expect("read crlf password");
        assert_eq!(&*loaded_crlf, "  spaced pass  ");

        let empty = tmp.path().join("empty.txt");
        fs::write(&empty, "\r\n").expect("write empty");
        assert!(read_tor_password_file(&empty).is_err());

        let multiline = tmp.path().join("multiline.txt");
        fs::write(&multiline, "line1\nline2\n").expect("write multiline");
        assert!(read_tor_password_file(&multiline).is_err());

        let with_nul = tmp.path().join("nul.txt");
        fs::write(&with_nul, b"abc\0def").expect("write nul");
        assert!(read_tor_password_file(&with_nul).is_err());

        let oversized = tmp.path().join("oversized.txt");
        fs::write(&oversized, vec![b'a'; MAX_TOR_PASSWORD_FILE_BYTES + 1])
            .expect("write oversized");
        let err = read_tor_password_file(&oversized).expect_err("oversized must fail");
        assert!(err.contains("exceeds"), "unexpected error: {err}");

        assert!(read_tor_password_file(&tmp.path().join("missing.txt")).is_err());
        assert!(read_tor_password_file(tmp.path()).is_err());
    }

    #[test]
    fn onion_addr_book_enforces_isolation_bounds_and_deduplication() {
        let tmp = TestTempDir::new("safecookie");
        let onion_path = tmp.path().join(ONION_PEERS_FILE_NAME);
        let clearnet_peers_path = tmp.path().join(crate::PEERS_FILE_NAME);

        let book = OnionAddrBook::new(4);
        assert!(book.is_empty());

        let pk1 = [0x01u8; 32];
        let pk2 = [0x02u8; 32];
        let pk3 = [0x03u8; 32];
        let pk4 = [0x04u8; 32];
        let pk5 = [0x05u8; 32];

        // Deduplication & zero-port / zero-pubkey rejection.
        assert!(!book.insert_pubkey([0u8; 32], 16125, 1, 100));
        assert!(!book.insert_pubkey(pk1, 0, 1, 100));
        assert!(book.insert_pubkey(pk1, 16125, 1, 100));
        assert!(!book.insert_pubkey(pk1, 16125, 1, 200));
        assert_eq!(book.len(), 1);

        // Proven peer (pk1) must survive eviction when capacity (4) is exceeded.
        let host1 = tor_v3_pubkey_to_onion(&pk1);
        book.record_success(&host1, 16125);
        assert!(book.insert_pubkey(pk2, 16125, 1, 101));
        assert!(book.insert_pubkey(pk3, 16125, 1, 102));
        assert!(book.insert_pubkey(pk4, 16125, 1, 103));
        assert_eq!(book.len(), 4);

        // Fifth unproven peer evicts oldest unproven peer (pk2), keeping proven pk1.
        assert!(book.insert_pubkey(pk5, 16125, 1, 104));
        assert_eq!(book.len(), 4);
        let sampled = book.sample_pubkeys(10, None);
        assert_eq!(sampled.len(), 4);
        assert!(sampled.contains(&(pk1, 16125)));
        assert!(!sampled.contains(&(pk2, 16125)));

        // Exclude self pubkey when sampling.
        let without_self = book.sample_pubkeys(10, Some(pk1));
        assert_eq!(without_self.len(), 3);
        assert!(!without_self.contains(&(pk1, 16125)));

        // Invalid checksummed onion host must be rejected.
        assert!(!book.insert_onion_host(&format!("{}.onion", "a".repeat(56)), 16125, 1, 100));

        // Persistence writes strictly to onion_peers.dat and never touches clearnet peers.dat.
        book.save_file(&onion_path).expect("save onion peers");
        assert!(onion_path.exists());
        assert!(!clearnet_peers_path.exists());

        let reloaded = OnionAddrBook::new(4);
        let count = reloaded.load_file(&onion_path).expect("reload onion peers");
        assert_eq!(count, 4);
        assert_eq!(reloaded.len(), 4);
    }

    #[test]
    fn onion_addr_book_demotes_and_expires_failing_proven_entries_and_caps_harvest() {
        // Fill a small book completely with proven entries, then fail one repeatedly.
        let book = OnionAddrBook::new(4);
        let mut pks = Vec::new();
        for i in 1u8..=6 {
            pks.push([i; 32]);
        }
        for pk in &pks[..4] {
            assert!(book.insert_pubkey(*pk, 16125, 1, 1_000));
            let host = tor_v3_pubkey_to_onion(pk);
            book.record_success(&host, 16125);
        }
        assert_eq!(book.len(), 4);

        // Fail pk[0] PROVEN_ONION_DEMOTE_FAILURES times -> demoted to evictable so pk[4] can enter!
        let failing_host = tor_v3_pubkey_to_onion(&pks[0]);
        for _ in 0..PROVEN_ONION_DEMOTE_FAILURES {
            book.record_failure(&failing_host, 16125);
        }
        assert!(
            book.insert_pubkey(pks[4], 16125, 1, 1_010),
            "demoted failing proven entry must not permanently capture table slot"
        );
        let sampled = book.sample_pubkeys(10, None);
        assert!(sampled.contains(&(pks[4], 16125)));
        assert!(!sampled.contains(&(pks[0], 16125)));

        // Hard expiry: failing another proven entry ONION_HARD_EXPIRE_FAILURES times removes it outright.
        let hard_fail_host = tor_v3_pubkey_to_onion(&pks[1]);
        for _ in 0..ONION_HARD_EXPIRE_FAILURES {
            book.record_failure(&hard_fail_host, 16125);
        }
        let sampled_after = book.sample_pubkeys(10, None);
        assert!(!sampled_after.contains(&(pks[1], 16125)));
        assert_eq!(book.len(), 3);

        // Per-peer cap & outbound harvest throttling bound inserts from a flood of gossiped onions.
        let big_book = OnionAddrBook::new(512);
        let mut batch = Vec::new();
        for i in 0u16..200 {
            let mut pk = [0x40u8; 32];
            pk[0..2].copy_from_slice(&i.to_le_bytes());
            batch.push(crate::p2p::TorV3AddrV2 {
                pubkey: pk,
                port: 16125,
                services: 1,
                time: 1_700_000_000,
            });
        }
        let per_peer = big_book.insert_many_addrv2(&batch, None);
        assert!(
            per_peer <= MAX_ONION_ADDRS_PER_PEER,
            "single peer addrv2 batch must be capped at {MAX_ONION_ADDRS_PER_PEER} (got {per_peer})"
        );
        // Repeated throttled harvests saturate the global outbound token bucket.
        let mut total_throttled = 0usize;
        for round in 1u16..=20 {
            let mut round_batch = Vec::new();
            for i in 0u16..64 {
                let mut pk = [0x80u8; 32];
                pk[0..2].copy_from_slice(&round.to_le_bytes());
                pk[2..4].copy_from_slice(&i.to_le_bytes());
                round_batch.push(crate::p2p::TorV3AddrV2 {
                    pubkey: pk,
                    port: 16125,
                    services: 1,
                    time: 1_700_000_000,
                });
            }
            total_throttled += big_book.insert_many_addrv2_throttled(&round_batch, None);
        }
        assert!(
            total_throttled <= ONION_OUTBOUND_HARVEST_BURST as usize,
            "global throttled harvest must not exceed burst {ONION_OUTBOUND_HARVEST_BURST} (got {total_throttled})"
        );
    }

    #[test]
    fn tor_cookie_file_requires_32_byte_regular_file_and_rejects_symlinks_and_fifos() {
        let tmp = TestTempDir::new("cookie-hardening");
        let good = tmp.path().join("good.cookie");
        fs::write(&good, [0xabu8; 32]).expect("write good cookie");
        assert_eq!(
            *read_tor_cookie_file(&good).expect("valid 32-byte cookie"),
            [0xabu8; 32]
        );

        let short = tmp.path().join("short.cookie");
        fs::write(&short, [0xabu8; 16]).expect("write short");
        assert!(read_tor_cookie_file(&short).is_err());

        let long = tmp.path().join("long.cookie");
        fs::write(&long, [0xabu8; 64]).expect("write long");
        assert!(read_tor_cookie_file(&long).is_err());

        assert!(read_tor_cookie_file(tmp.path()).is_err());

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.cookie");
            std::os::unix::fs::symlink(&good, &link).expect("create symlink");
            let err = read_tor_cookie_file(&link).expect_err("symlink cookie must be rejected");
            assert!(err.contains("symlink"), "unexpected error: {err}");

            // Create a named pipe (FIFO) and ensure reading fails immediately without hanging.
            let fifo = tmp.path().join("hang.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("run mkfifo");
            assert!(status.success(), "mkfifo failed");
            let err_fifo =
                read_tor_cookie_file(&fifo).expect_err("FIFO cookie must fail immediately");
            assert!(
                err_fifo.contains("regular file"),
                "unexpected FIFO error: {err_fifo}"
            );
        }
    }

    #[tokio::test]
    async fn tor_control_reconnect_updates_shared_ephemeral_onion_endpoint() {
        let tmp = TestTempDir::new("reconnect-onion");
        let cookie_path = tmp.path().join("control.authcookie");
        let cookie_bytes = [0x42u8; 32];
        fs::write(&cookie_path, cookie_bytes).expect("write cookie");

        let pk1 = [0x11u8; 32];
        let pk2 = [0x22u8; 32];
        let sid1 = tor_v3_pubkey_to_service_id(&pk1);
        let sid2 = tor_v3_pubkey_to_service_id(&pk2);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let control_addr = listener.local_addr().expect("addr");
        let cookie_srv = cookie_path.clone();
        let sid1_srv = sid1.clone();
        let sid2_srv = sid2.clone();

        let server = tokio::spawn(async move {
            for session_idx in 0..2 {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut reader = BufReader::new(sock);
                let mut line = String::new();

                line.clear();
                reader.read_line(&mut line).await.expect("protocolinfo");
                let resp = format!(
                    "250-PROTOCOLINFO 1\r\n250-AUTH METHODS=SAFECOOKIE COOKIEFILE=\"{}\"\r\n250 OK\r\n",
                    cookie_srv.display()
                );
                reader.get_mut().write_all(resp.as_bytes()).await.unwrap();

                line.clear();
                reader.read_line(&mut line).await.expect("authchallenge");
                let client_nonce_hex = line
                    .trim()
                    .strip_prefix("AUTHCHALLENGE SAFECOOKIE ")
                    .expect("AUTHCHALLENGE prefix");
                let client_nonce = decode_hex_32(client_nonce_hex).expect("client nonce");
                let server_nonce = [0x88u8; 32];
                let mut transcript = [0u8; 96];
                transcript[..32].copy_from_slice(&cookie_bytes);
                transcript[32..64].copy_from_slice(&client_nonce);
                transcript[64..96].copy_from_slice(&server_nonce);
                let server_hash = hmac_sha256(TOR_SAFECOOKIE_SERVER_KEY, &transcript);
                let challenge_resp = format!(
                    "250 AUTHCHALLENGE SERVERHASH={} SERVERNONCE={}\r\n",
                    encode_hex_upper(&server_hash),
                    encode_hex_upper(&server_nonce),
                );
                reader
                    .get_mut()
                    .write_all(challenge_resp.as_bytes())
                    .await
                    .unwrap();

                line.clear();
                reader.read_line(&mut line).await.expect("auth");
                reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();

                line.clear();
                reader.read_line(&mut line).await.expect("add_onion");
                let sid = if session_idx == 0 {
                    &sid1_srv
                } else {
                    &sid2_srv
                };
                let reply = format!("250-ServiceID={sid}\r\n250 OK\r\n");
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();

                if session_idx == 0 {
                    // Drop connection on first keepalive GETINFO to force ControlPort reconnect.
                    line.clear();
                    let _ = reader.read_line(&mut line).await;
                    drop(reader);
                } else {
                    // Hold session 2 until DEL_ONION on shutdown.
                    loop {
                        line.clear();
                        let n = reader.read_line(&mut line).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        if line.starts_with("GETINFO") {
                            reader
                                .get_mut()
                                .write_all(b"250-version=0.4.8.12\r\n250 OK\r\n")
                                .await
                                .unwrap();
                        } else if line.starts_with("DEL_ONION") {
                            reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();
                            break;
                        }
                    }
                }
            }
        });

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut cfg = TorHiddenServiceConfig::new(
            control_addr,
            TorControlAuth::default(),
            16125,
            16125,
            None, // ephemeral (no persisted key) -> reconnect mints a fresh ServiceID
        );
        cfg.keepalive_interval = Duration::from_millis(40);
        cfg.reconnect_initial_backoff = Duration::from_millis(20);

        let updates = Arc::new(Mutex::new(Vec::<String>::new()));
        let updates_cb = Arc::clone(&updates);
        let (shared, handle) = start_tor_hidden_service_shared(
            cfg,
            Some(Arc::new(move |ep: LocalOnionEndpoint| {
                if let Ok(mut guard) = updates_cb.lock() {
                    guard.push(ep.service_id);
                }
            })),
            shutdown_rx,
        )
        .await
        .expect("start shared hidden service");

        assert_eq!(shared.get().service_id, sid1);

        // Wait for keepalive failure + reconnect to mint sid2 and update shared endpoint.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while shared.get().service_id != sid2 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(shared.get().service_id, sid2);
        assert_eq!(shared.get().pubkey, pk2);
        assert!(updates.lock().unwrap().contains(&sid2));

        let _ = shutdown_tx.send(true);
        handle.await.expect("handle join");
        server.await.expect("server join");
    }
}
