//! Fusion Parallel Asset (PA) Native-FLUX Multi-Claim Client.
//!
//! Wire-compatible with Flux Fusion (`https://fusion.runonflux.io`) and SSP Wallet's
//! one-click native FLUX Parallel Asset claim flow (`PArewards.tsx`):
//! - `GET /coinbase/multiavailable/{address}`: quote claimable Parallel Asset rewards,
//!   mining/swap fees, and net native FLUX received.
//! - `GET /messagephrase`: fetch single-use challenge phrase to sign.
//! - `POST /coinbase/multiclaim`: submit `"Zelcash Signed Message:\n"` compact ECDSA
//!   signature for Standard P2PKH (`t1...`) or SSP 2-of-2 P2SH (`t3...`, single-sig Half-1
//!   + `redeemScript` + `publicKey` + `fluxid`) addresses.
//! - `GET /coinbase/claimed?address={address}`: fetch recent PA claim history.
//!
//! Privacy & hardening guarantees:
//! - Strictly on-demand (zero passive polling or background requests).
//! - Fail-closed Tor / SOCKS5 routing: when `--tor` or `--proxy` is active, remote
//!   HTTPS endpoints ALWAYS route through SOCKS5 (`ATYP=0x03` remote DNS + RFC 1929
//!   per-request stream isolation under `--tor`) wrapped in `rustls` + `webpki-roots`.
//!   Never falls back to clearnet or OS DNS resolution.
//! - HTTP redirects are disabled, timeouts are strictly enforced, response bodies are
//!   hard-capped at 256 KiB, challenge phrases are strictly validated before signing,
//!   and every returned string is passed through `sanitize_terminal_text`.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use fluxd_consensus::money::COIN;
use fluxd_consensus::params::Network;
use fluxd_primitives::address::address_to_script_pubkey;
use fluxd_script::standard::{classify_script_pubkey, ScriptType};
use rand::RngCore;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::fluxnode_manager::parse_strict_txid_hex;
use crate::p2p::sanitize_terminal_text;
use crate::ssp::{hex_encode, sign_flux_message, SspVaultState};
use crate::wallet::Wallet;

pub const DEFAULT_FUSION_API_URL: &str = "https://fusion.runonflux.io";

const FUSION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FUSION_IO_TIMEOUT: Duration = Duration::from_secs(12);
/// Hard wall-clock deadline covering TCP connect, SOCKS5 handshake, TLS handshake, and HTTP body.
const FUSION_TOTAL_DEADLINE: Duration = Duration::from_secs(20);
const MAX_FUSION_STATUS_LINE_BYTES: usize = 4 * 1024;
const MAX_FUSION_HEADERS_BYTES: usize = 16 * 1024;
const MAX_FUSION_RESPONSE_BYTES: usize = 256 * 1024;
const MIN_FUSION_CHALLENGE_LEN: usize = 16;
const MAX_FUSION_CHALLENGE_LEN: usize = 128;
const MIN_FUSION_CHALLENGE_TS_MS: u64 = 1_577_836_800_000; // 2020-01-01T00:00:00Z
const MAX_FUSION_ERROR_CHARS: usize = 240;

const SOCKS5_VERSION: u8 = 0x05;
const SOCKS5_AUTH_NO_AUTH: u8 = 0x00;
const SOCKS5_AUTH_USER_PASS: u8 = 0x02;
const SOCKS5_AUTH_NO_ACCEPTABLE: u8 = 0xff;
const SOCKS5_RFC1929_VERSION: u8 = 0x01;
const SOCKS5_CMD_CONNECT: u8 = 0x01;
const SOCKS5_ATYP_IPV4: u8 = 0x01;
const SOCKS5_ATYP_DOMAIN: u8 = 0x03;
const SOCKS5_ATYP_IPV6: u8 = 0x04;

/// Parsed quote returned by `GET /coinbase/multiavailable/{address}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FusionPaQuote {
    pub address: String,
    pub total_claim_flux: f64,
    pub total_mining_fees_flux: f64,
    pub total_swap_fees_flux: f64,
    pub total_fee_flux: f64,
    pub total_reward_flux: f64,
    pub total_claim_zat: i64,
    pub total_fee_zat: i64,
    pub total_reward_zat: i64,
    pub via_tor_or_proxy: bool,
}

impl FusionPaQuote {
    pub fn is_claimable(&self) -> bool {
        self.total_reward_zat > 0
    }
}

/// Result returned after submitting `POST /coinbase/multiclaim`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FusionClaimResult {
    pub address: String,
    pub txid: String,
    pub ownership_kind: String,
    pub via_tor_or_proxy: bool,
}

/// Sanitized historical claim record returned by `GET /coinbase/claimed?address={address}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FusionClaimHistoryEntry {
    pub txid: String,
    pub chain: String,
    pub amount_flux: f64,
    pub status: String,
    pub timestamp: Option<u64>,
}

/// Proxy configuration passed to Fusion requests (explicit for unit tests, defaults to node globals).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FusionProxyConfig {
    pub proxy: Option<SocketAddr>,
    pub require_rfc1929_tor: bool,
}

impl FusionProxyConfig {
    pub fn from_runtime() -> Self {
        Self {
            proxy: crate::configured_p2p_proxy(),
            require_rfc1929_tor: crate::configured_p2p_proxy_is_tor(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedFusionUrl {
    is_https: bool,
    host: String,
    port: u16,
    host_header: String,
    base_path: String,
    literal_loopback: Option<SocketAddr>,
}

/// Validates a Fusion API base URL (`https://...` for remote hosts; `http://` on loopback only).
pub fn validate_fusion_api_url(url: &str) -> Result<(), String> {
    parse_fusion_url(url).map(|_| ())
}

fn parse_fusion_url(url: &str) -> Result<ParsedFusionUrl, String> {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Fusion API URL must use https:// (or http:// on loopback only)".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control() || c.is_control())
    {
        return Err("Fusion API URL must not contain whitespace or control characters".to_string());
    }
    let (is_https, after_scheme) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err("Fusion API URL must use https:// (or http:// on loopback only)".to_string());
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let path_part = &after_scheme[authority_end..];
    if path_part.contains('?') || path_part.contains('#') {
        return Err(
            "Fusion API base URL must not contain query or fragment components".to_string(),
        );
    }
    if authority.is_empty() {
        return Err("Fusion API URL is missing a host".to_string());
    }
    if authority.contains('@') || authority.contains('\\') {
        return Err("Fusion API URL authority contains forbidden characters".to_string());
    }

    let default_port = if is_https { 443 } else { 80 };
    let (host, port_opt) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| "invalid IPv6 bracket in Fusion API URL".to_string())?;
        let host_str = &stripped[..end];
        if host_str.parse::<Ipv6Addr>().is_err() {
            return Err("invalid IPv6 address in Fusion API URL".to_string());
        }
        let rest = &stripped[end + 1..];
        let port = if rest.is_empty() {
            None
        } else if let Some(p_str) = rest.strip_prefix(':') {
            let p = p_str
                .parse::<u16>()
                .map_err(|_| "invalid port in Fusion API URL".to_string())?;
            if p == 0 {
                return Err("Fusion API URL port cannot be 0".to_string());
            }
            Some(p)
        } else {
            return Err("malformed authority in Fusion API URL".to_string());
        };
        (host_str.to_string(), port)
    } else if let Some((h, p_str)) = authority.split_once(':') {
        if h.is_empty() || h.contains('[') || h.contains(']') || p_str.contains(':') {
            return Err("malformed host:port in Fusion API URL".to_string());
        }
        let p = p_str
            .parse::<u16>()
            .map_err(|_| "invalid port in Fusion API URL".to_string())?;
        if p == 0 {
            return Err("Fusion API URL port cannot be 0".to_string());
        }
        (h.to_string(), Some(p))
    } else {
        if authority.contains('[') || authority.contains(']') {
            return Err("malformed host in Fusion API URL".to_string());
        }
        (authority.to_string(), None)
    };

    let port = port_opt.unwrap_or(default_port);
    let literal_loopback = if host == "127.0.0.1" {
        Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
    } else if host == "::1" {
        Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port))
    } else {
        None
    };

    if !is_https && literal_loopback.is_none() && !host.eq_ignore_ascii_case("localhost") {
        return Err(format!(
            "refusing insecure plaintext http:// Fusion API URL '{trimmed}'; use https:// for remote Fusion endpoints"
        ));
    }
    if host.len() > 253 {
        return Err("Fusion API hostname exceeds 253 characters".to_string());
    }

    let host_header = if host.contains(':') {
        if port_opt.is_some() {
            format!("[{host}]:{port}")
        } else {
            format!("[{host}]")
        }
    } else if port_opt.is_some() {
        format!("{host}:{port}")
    } else {
        host.clone()
    };

    Ok(ParsedFusionUrl {
        is_https,
        host,
        port,
        host_header,
        base_path: path_part.trim_end_matches('/').to_string(),
        literal_loopback,
    })
}

fn shared_tls_client_config() -> &'static Arc<ClientConfig> {
    static TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    TLS_CONFIG.get_or_init(|| {
        let mut root_store = RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        Arc::new(config)
    })
}

fn encode_hex_8(bytes: [u8; 8]) -> [u8; 16] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 16];
    for (i, b) in bytes.into_iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0x0f) as usize];
    }
    out
}

fn remaining_timeout(deadline: Instant, cap: Duration) -> Result<Duration, String> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err("Fusion request exceeded total deadline".to_string());
    }
    Ok(rem.min(cap).max(Duration::from_millis(1)))
}

/// Wrapper around `TcpStream` enforcing a single monotonic wall-clock deadline across every
/// `read` and `write` call (including TLS handshakes and trickle-byte HTTP responses, L6).
struct DeadlineStream {
    inner: TcpStream,
    deadline: Instant,
}

impl DeadlineStream {
    fn new(inner: TcpStream, deadline: Instant) -> Self {
        Self { inner, deadline }
    }

    fn apply_timeout(&self) -> std::io::Result<()> {
        let rem = self.deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "Fusion request exceeded total deadline",
            ));
        }
        let budget = rem.min(FUSION_IO_TIMEOUT).max(Duration::from_millis(1));
        let _ = self.inner.set_read_timeout(Some(budget));
        let _ = self.inner.set_write_timeout(Some(budget));
        Ok(())
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.apply_timeout()?;
        self.inner.read(buf)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.apply_timeout()?;
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.apply_timeout()?;
        self.inner.flush()
    }
}

/// Synchronous RFC 1928 / RFC 1929 SOCKS5 CONNECT with `ATYP=0x03` hostname resolution inside Tor/proxy.
fn connect_tcp_via_socks5_host(
    proxy: SocketAddr,
    host: &str,
    port: u16,
    require_rfc1929: bool,
    deadline: Instant,
) -> Result<DeadlineStream, String> {
    if host.is_empty() || host.len() > 255 {
        return Err("invalid destination hostname length for SOCKS5".to_string());
    }
    let connect_budget = remaining_timeout(deadline, FUSION_CONNECT_TIMEOUT)?;
    let tcp = TcpStream::connect_timeout(&proxy, connect_budget)
        .map_err(|e| format!("failed to connect to Tor/SOCKS5 proxy {proxy}: {e}"))?;
    let mut stream = DeadlineStream::new(tcp, deadline);

    // Greeting: require RFC 1929 (`0x02`) in `--tor` mode; offer `0x00` + `0x02` in `--proxy` mode.
    if require_rfc1929 {
        stream
            .write_all(&[SOCKS5_VERSION, 0x01, SOCKS5_AUTH_USER_PASS])
            .map_err(|e| format!("SOCKS5 proxy {proxy} greeting write failed: {e}"))?;
    } else {
        stream
            .write_all(&[
                SOCKS5_VERSION,
                0x02,
                SOCKS5_AUTH_NO_AUTH,
                SOCKS5_AUTH_USER_PASS,
            ])
            .map_err(|e| format!("SOCKS5 proxy {proxy} greeting write failed: {e}"))?;
    }

    let mut greeting_resp = [0u8; 2];
    stream
        .read_exact(&mut greeting_resp)
        .map_err(|e| format!("SOCKS5 proxy {proxy} greeting read failed: {e}"))?;
    if greeting_resp[0] != SOCKS5_VERSION {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned unsupported version 0x{:02x}",
            greeting_resp[0]
        ));
    }
    match greeting_resp[1] {
        SOCKS5_AUTH_USER_PASS => {
            let mut entropy = [0u8; 16];
            rand::rngs::OsRng.fill_bytes(&mut entropy);
            let mut u = [0u8; 8];
            let mut p = [0u8; 8];
            u.copy_from_slice(&entropy[..8]);
            p.copy_from_slice(&entropy[8..]);
            let user = encode_hex_8(u);
            let pass = encode_hex_8(p);

            let mut auth_req = [0u8; 1 + 1 + 16 + 1 + 16];
            auth_req[0] = SOCKS5_RFC1929_VERSION;
            auth_req[1] = user.len() as u8;
            auth_req[2..18].copy_from_slice(&user);
            auth_req[18] = pass.len() as u8;
            auth_req[19..35].copy_from_slice(&pass);
            stream
                .write_all(&auth_req)
                .map_err(|e| format!("SOCKS5 proxy {proxy} RFC 1929 auth write failed: {e}"))?;
            let mut auth_resp = [0u8; 2];
            stream
                .read_exact(&mut auth_resp)
                .map_err(|e| format!("SOCKS5 proxy {proxy} RFC 1929 auth read failed: {e}"))?;
            if auth_resp[0] != SOCKS5_RFC1929_VERSION || auth_resp[1] != 0x00 {
                return Err(format!(
                    "SOCKS5 proxy {proxy} rejected RFC 1929 stream isolation auth (status 0x{:02x})",
                    auth_resp[1]
                ));
            }
        }
        SOCKS5_AUTH_NO_AUTH if !require_rfc1929 => {}
        SOCKS5_AUTH_NO_AUTH => {
            return Err(format!(
                "SOCKS5 proxy {proxy} refused RFC 1929 stream isolation required by --tor"
            ));
        }
        SOCKS5_AUTH_NO_ACCEPTABLE => {
            return Err(format!(
                "SOCKS5 proxy {proxy} has no acceptable auth method (refusing clearnet fallback)"
            ));
        }
        other => {
            return Err(format!(
                "SOCKS5 proxy {proxy} returned unsupported auth method 0x{other:02x}"
            ));
        }
    }

    // CONNECT request using ATYP=0x03 (domain name) so DNS resolves strictly inside Tor/proxy.
    let mut req = Vec::with_capacity(7 + host.len());
    req.push(SOCKS5_VERSION);
    req.push(SOCKS5_CMD_CONNECT);
    req.push(0x00);
    req.push(SOCKS5_ATYP_DOMAIN);
    req.push(host.len() as u8);
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    stream
        .write_all(&req)
        .map_err(|e| format!("SOCKS5 CONNECT write failed: {e}"))?;

    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .map_err(|e| format!("SOCKS5 CONNECT reply read failed: {e}"))?;
    if head[0] != SOCKS5_VERSION {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned invalid reply version 0x{:02x}",
            head[0]
        ));
    }
    if head[2] != 0x00 {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned non-zero RSV byte 0x{:02x}",
            head[2]
        ));
    }
    if head[1] != 0x00 {
        return Err(format!(
            "SOCKS5 proxy {proxy} refused connection to {host}:{port} (code 0x{:02x})",
            head[1]
        ));
    }
    match head[3] {
        SOCKS5_ATYP_IPV4 => {
            let mut skip = [0u8; 6];
            stream
                .read_exact(&mut skip)
                .map_err(|e| format!("SOCKS5 IPv4 bind read failed: {e}"))?;
        }
        SOCKS5_ATYP_IPV6 => {
            let mut skip = [0u8; 18];
            stream
                .read_exact(&mut skip)
                .map_err(|e| format!("SOCKS5 IPv6 bind read failed: {e}"))?;
        }
        SOCKS5_ATYP_DOMAIN => {
            let mut len_buf = [0u8; 1];
            stream
                .read_exact(&mut len_buf)
                .map_err(|e| format!("SOCKS5 domain bind len read failed: {e}"))?;
            if len_buf[0] == 0 {
                return Err(format!(
                    "SOCKS5 proxy {proxy} returned zero-length bind domain"
                ));
            }
            let mut skip = vec![0u8; usize::from(len_buf[0]) + 2];
            stream
                .read_exact(&mut skip)
                .map_err(|e| format!("SOCKS5 domain bind read failed: {e}"))?;
        }
        atyp => {
            return Err(format!("SOCKS5 proxy returned unknown ATYP 0x{atyp:02x}"));
        }
    }

    Ok(stream)
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
    label: &str,
) -> Result<String, String> {
    let mut buf = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .map_err(|e| format!("failed reading Fusion {label}: {e}"))?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                return Err(format!(
                    "Fusion {label} exceeded maximum size of {max_bytes} bytes"
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let n = available.len();
        if buf.len().saturating_add(n) > max_bytes {
            return Err(format!(
                "Fusion {label} exceeded maximum size of {max_bytes} bytes"
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(n);
    }
    String::from_utf8(buf).map_err(|_| format!("Fusion {label} is not valid UTF-8"))
}

fn read_body_bounded<R: Read>(reader: &mut R, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(format!(
                        "Fusion response body exceeded maximum size of {max_bytes} bytes"
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("failed reading Fusion response body: {e}")),
        }
    }
}

fn read_chunked_body_bounded<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let size_line = read_line_bounded(reader, 1024, "chunk header")?;
        let size_hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| "Fusion returned malformed chunked encoding".to_string())?;
        if chunk_len == 0 {
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(format!(
                "Fusion response body exceeded maximum size of {max_bytes} bytes"
            ));
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader
            .read_exact(&mut out[start..])
            .map_err(|e| format!("failed reading Fusion chunk payload: {e}"))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|e| format!("failed reading Fusion chunk trailer: {e}"))?;
    }
    Ok(out)
}

fn send_http11_exchange<S: Read + Write>(
    mut stream: S,
    method: &str,
    target: &str,
    host_header: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), String> {
    let mut req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: fluxd-rust/{}\r\nAccept: application/json\r\nConnection: close\r\n",
        env!("CARGO_PKG_VERSION")
    );
    for (k, v) in extra_headers {
        if k.chars().any(|c| c == '\r' || c == '\n') || v.chars().any(|c| c == '\r' || c == '\n') {
            return Err("invalid HTTP header value".to_string());
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(payload) = body {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("failed writing Fusion HTTP request headers: {e}"))?;
    if let Some(payload) = body {
        stream
            .write_all(payload)
            .map_err(|e| format!("failed writing Fusion HTTP request body: {e}"))?;
    }
    stream
        .flush()
        .map_err(|e| format!("failed flushing Fusion HTTP request: {e}"))?;

    let mut reader = BufReader::new(stream);
    let status_line = read_line_bounded(&mut reader, MAX_FUSION_STATUS_LINE_BYTES, "status line")?;
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or("");
    if !proto.starts_with("HTTP/1.") {
        return Err("Fusion returned non-HTTP/1.x status line".to_string());
    }
    let status_code = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "Fusion returned invalid HTTP status code".to_string())?;

    let mut header_bytes = 0usize;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let line = read_line_bounded(&mut reader, MAX_FUSION_HEADERS_BYTES, "response header")?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        header_bytes = header_bytes.saturating_add(line.len());
        if header_bytes > MAX_FUSION_HEADERS_BYTES {
            return Err("Fusion response headers exceeded maximum size".to_string());
        }
        if let Some((name, val)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = val.trim().parse::<usize>() {
                    if len > MAX_FUSION_RESPONSE_BYTES {
                        return Err(format!(
                            "Fusion response Content-Length ({len}) exceeds cap of {MAX_FUSION_RESPONSE_BYTES} bytes"
                        ));
                    }
                    content_length = Some(len);
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    if (300..400).contains(&status_code) {
        return Err(format!(
            "Fusion returned unexpected HTTP redirect ({status_code}); redirects are disabled for security"
        ));
    }

    let resp_body = if chunked {
        read_chunked_body_bounded(&mut reader, MAX_FUSION_RESPONSE_BYTES)?
    } else if let Some(len) = content_length {
        let mut exact = vec![0u8; len];
        reader
            .read_exact(&mut exact)
            .map_err(|e| format!("failed reading Fusion response body: {e}"))?;
        exact
    } else {
        read_body_bounded(&mut reader, MAX_FUSION_RESPONSE_BYTES)?
    };

    Ok((status_code, resp_body))
}

fn fusion_http_request(
    base_url: &str,
    endpoint: &str,
    method: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&[u8]>,
    proxy_cfg: FusionProxyConfig,
) -> Result<(u16, Vec<u8>, bool), String> {
    let parsed = parse_fusion_url(base_url)?;
    let target = format!("{}{}", parsed.base_path, endpoint);
    let deadline = Instant::now() + FUSION_TOTAL_DEADLINE;

    // 1. Direct literal loopback (`127.0.0.1` / `[::1]`): never leaks DNS, works in local tests & bridges.
    if let Some(loopback_addr) = parsed.literal_loopback {
        if !parsed.is_https {
            let connect_budget = remaining_timeout(deadline, FUSION_CONNECT_TIMEOUT)?;
            let tcp = TcpStream::connect_timeout(&loopback_addr, connect_budget).map_err(|e| {
                format!("failed connecting to local Fusion endpoint {loopback_addr}: {e}")
            })?;
            let stream = DeadlineStream::new(tcp, deadline);
            let (status, resp) = send_http11_exchange(
                stream,
                method,
                &target,
                &parsed.host_header,
                extra_headers,
                body,
            )?;
            return Ok((status, resp, false));
        }
    }

    // 2. Active `--tor` / `--proxy` privacy mode: ALWAYS route via SOCKS5 (`ATYP=0x03`), fail closed!
    if let Some(proxy_addr) = proxy_cfg.proxy {
        if !parsed.is_https {
            return Err(
                "refusing plaintext http:// Fusion API over --tor/--proxy; use https://fusion.runonflux.io or a literal 127.0.0.1 loopback bridge"
                    .to_string(),
            );
        }
        let stream = connect_tcp_via_socks5_host(
            proxy_addr,
            &parsed.host,
            parsed.port,
            proxy_cfg.require_rfc1929_tor,
            deadline,
        )?;
        let server_name = ServerName::try_from(parsed.host.clone())
            .map_err(|_| format!("invalid TLS server name '{}'", parsed.host))?;
        let conn = ClientConnection::new(shared_tls_client_config().clone(), server_name)
            .map_err(|e| format!("failed to initialize TLS client for Fusion: {e}"))?;
        let tls_stream = StreamOwned::new(conn, stream);
        let (status, resp) = send_http11_exchange(
            tls_stream,
            method,
            &target,
            &parsed.host_header,
            extra_headers,
            body,
        )?;
        return Ok((status, resp, true));
    }

    // 3. Clearnet direct HTTPS (or localhost http).
    let addrs: Vec<SocketAddr> = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|e| format!("failed resolving Fusion host '{}': {e}", parsed.host))?
        .collect();
    if addrs.is_empty() {
        return Err(format!(
            "no addresses resolved for Fusion host '{}'",
            parsed.host
        ));
    }
    let mut last_err = String::new();
    let mut connected: Option<TcpStream> = None;
    for addr in addrs.iter().take(4) {
        let connect_budget = remaining_timeout(deadline, FUSION_CONNECT_TIMEOUT)?;
        match TcpStream::connect_timeout(addr, connect_budget) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = e.to_string(),
        }
    }
    let tcp = connected.ok_or_else(|| {
        format!(
            "failed connecting to Fusion API '{}' ({last_err})",
            parsed.host
        )
    })?;
    let stream = DeadlineStream::new(tcp, deadline);

    if parsed.is_https {
        let server_name = ServerName::try_from(parsed.host.clone())
            .map_err(|_| format!("invalid TLS server name '{}'", parsed.host))?;
        let conn = ClientConnection::new(shared_tls_client_config().clone(), server_name)
            .map_err(|e| format!("failed to initialize TLS client for Fusion: {e}"))?;
        let tls_stream = StreamOwned::new(conn, stream);
        let (status, resp) = send_http11_exchange(
            tls_stream,
            method,
            &target,
            &parsed.host_header,
            extra_headers,
            body,
        )?;
        Ok((status, resp, false))
    } else {
        let (status, resp) = send_http11_exchange(
            stream,
            method,
            &target,
            &parsed.host_header,
            extra_headers,
            body,
        )?;
        Ok((status, resp, false))
    }
}

fn sanitize_error_snippet(raw: &str) -> String {
    let cleaned = sanitize_terminal_text(raw);
    let mut chars = cleaned.chars();
    let head: String = chars.by_ref().take(MAX_FUSION_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

fn extract_fusion_error(val: &Value) -> String {
    if let Some(msg) = val
        .get("data")
        .and_then(|d| d.get("message").or_else(|| d.get("error")))
        .and_then(|m| m.as_str())
    {
        return sanitize_error_snippet(msg);
    }
    if let Some(msg) = val.get("data").and_then(|d| d.as_str()) {
        return sanitize_error_snippet(msg);
    }
    if let Some(msg) = val.get("message").and_then(|m| m.as_str()) {
        return sanitize_error_snippet(msg);
    }
    "Fusion API returned an error".to_string()
}

fn json_number_as_nonneg_flux(v: Option<&Value>) -> Result<f64, String> {
    let Some(val) = v else {
        return Ok(0.0);
    };
    let n = if let Some(f) = val.as_f64() {
        f
    } else if let Some(s) = val.as_str() {
        s.trim()
            .parse::<f64>()
            .map_err(|_| "Fusion returned non-numeric FLUX amount".to_string())?
    } else {
        return Err("Fusion returned invalid FLUX amount type".to_string());
    };
    if !n.is_finite() || n < 0.0 || n > 100_000_000.0 {
        return Err("Fusion returned out-of-range FLUX amount".to_string());
    }
    Ok(n)
}

fn flux_to_zat(flux: f64) -> i64 {
    (flux * (COIN as f64)).round() as i64
}

/// Strictly validates a Fusion `/messagephrase` challenge before signing anything with wallet keys.
///
/// Requires `16..=128` ASCII alphanumeric characters beginning with a 13-digit millisecond Unix
/// timestamp (`>= 2020-01-01`), rejecting arbitrary human-readable text or control bytes (L7).
pub fn validate_fusion_challenge_phrase(phrase: &str) -> Result<String, String> {
    let trimmed = phrase.trim();
    if trimmed.len() < MIN_FUSION_CHALLENGE_LEN || trimmed.len() > MAX_FUSION_CHALLENGE_LEN {
        return Err(format!(
            "Fusion message phrase length must be between {MIN_FUSION_CHALLENGE_LEN} and {MAX_FUSION_CHALLENGE_LEN} characters"
        ));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(
            "Fusion message phrase must contain ASCII alphanumeric characters only".to_string(),
        );
    }
    let ts_prefix = &trimmed[..13];
    if !ts_prefix.bytes().all(|b| b.is_ascii_digit()) {
        return Err(
            "Fusion message phrase must begin with a 13-digit millisecond timestamp".to_string(),
        );
    }
    let ts_ms = ts_prefix
        .parse::<u64>()
        .map_err(|_| "Fusion message phrase timestamp is invalid".to_string())?;
    if ts_ms < MIN_FUSION_CHALLENGE_TS_MS {
        return Err("Fusion message phrase timestamp is out of range".to_string());
    }
    Ok(trimmed.to_string())
}

fn validate_flux_address_for_fusion(address: &str, network: Network) -> Result<String, String> {
    let trimmed = address.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return Err("invalid Flux address format for Fusion".to_string());
    }
    address_to_script_pubkey(trimmed, network).map_err(|_| {
        format!("'{trimmed}' is not a valid transparent Flux address for {network:?}")
    })?;
    Ok(trimmed.to_string())
}

/// Checks available native-FLUX Parallel Asset rewards for `address` via
/// `GET {base_url}/coinbase/multiavailable/{address}`.
pub fn check_pa_available(
    address: &str,
    flux_id: Option<&str>,
    network: Network,
    base_url: &str,
    proxy_cfg: FusionProxyConfig,
) -> Result<FusionPaQuote, String> {
    let clean_addr = validate_flux_address_for_fusion(address, network)?;
    let endpoint = format!("/coinbase/multiavailable/{clean_addr}");
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(fid) = flux_id.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("fluxid", fid));
    }

    let (status, body, via_proxy) =
        fusion_http_request(base_url, &endpoint, "GET", &headers, None, proxy_cfg)?;
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
        format!(
            "Fusion API returned non-JSON response (HTTP {status}): {}",
            sanitize_error_snippet(&String::from_utf8_lossy(&body))
        )
    })?;

    if !(200..300).contains(&status) {
        return Err(format!(
            "Fusion check failed (HTTP {status}): {}",
            extract_fusion_error(&parsed)
        ));
    }

    let api_status = parsed.get("status").and_then(|s| s.as_str()).unwrap_or("");
    if !api_status.eq_ignore_ascii_case("success") {
        let msg = extract_fusion_error(&parsed);
        // Treat only explicit "no rewards / nothing to claim" responses cleanly as 0 quote (L15).
        let lower = msg.to_ascii_lowercase();
        if lower.contains("no claimable")
            || lower.contains("no rewards")
            || lower.contains("nothing to claim")
            || lower.contains("no parallel assets")
            || lower.contains("no available")
        {
            return Ok(FusionPaQuote {
                address: clean_addr,
                total_claim_flux: 0.0,
                total_mining_fees_flux: 0.0,
                total_swap_fees_flux: 0.0,
                total_fee_flux: 0.0,
                total_reward_flux: 0.0,
                total_claim_zat: 0,
                total_fee_zat: 0,
                total_reward_zat: 0,
                via_tor_or_proxy: via_proxy,
            });
        }
        return Err(format!("Fusion check error: {msg}"));
    }

    let data = parsed
        .get("data")
        .ok_or_else(|| "Fusion response missing 'data' object".to_string())?;
    let total_claim_flux = json_number_as_nonneg_flux(data.get("totalClaim"))?;
    let total_mining_fees_flux = json_number_as_nonneg_flux(data.get("totalMiningFees"))?;
    let total_swap_fees_flux = json_number_as_nonneg_flux(data.get("totalSwapFees"))?;
    let total_fee_flux = json_number_as_nonneg_flux(data.get("totalFee"))?;
    let total_reward_flux = json_number_as_nonneg_flux(data.get("totalReward"))?;

    Ok(FusionPaQuote {
        address: clean_addr,
        total_claim_flux,
        total_mining_fees_flux,
        total_swap_fees_flux,
        total_fee_flux,
        total_reward_flux,
        total_claim_zat: flux_to_zat(total_claim_flux),
        total_fee_zat: flux_to_zat(total_fee_flux),
        total_reward_zat: flux_to_zat(total_reward_flux),
        via_tor_or_proxy: via_proxy,
    })
}

/// Fetches and validates a fresh challenge phrase from `GET {base_url}/messagephrase`.
pub fn fetch_message_phrase(
    base_url: &str,
    proxy_cfg: FusionProxyConfig,
) -> Result<(String, bool), String> {
    let (status, body, via_proxy) =
        fusion_http_request(base_url, "/messagephrase", "GET", &[], None, proxy_cfg)?;
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
        format!(
            "Fusion messagephrase returned non-JSON response (HTTP {status}): {}",
            sanitize_error_snippet(&String::from_utf8_lossy(&body))
        )
    })?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Fusion messagephrase failed (HTTP {status}): {}",
            extract_fusion_error(&parsed)
        ));
    }
    let api_status = parsed.get("status").and_then(|s| s.as_str()).unwrap_or("");
    if !api_status.eq_ignore_ascii_case("success") {
        return Err(format!(
            "Fusion messagephrase error: {}",
            extract_fusion_error(&parsed)
        ));
    }
    let phrase = parsed
        .get("data")
        .and_then(|d| d.as_str())
        .ok_or_else(|| "Fusion messagephrase response missing string 'data'".to_string())?;
    let validated = validate_fusion_challenge_phrase(phrase)?;
    Ok((validated, via_proxy))
}

/// Signs and submits a one-click native-FLUX Parallel Asset claim (`POST /coinbase/multiclaim`)
/// for either a Standard (`t1...` P2PKH) or SSP 2-of-2 (`t3...` P2SH) address owned by this wallet.
///
/// Lock discipline: never holds `ssp_vault_lock` or `wallet` mutex across network I/O.
pub fn claim_pa_native_flux(
    wallet: &Mutex<Wallet>,
    data_dir: &Path,
    address: &str,
    network: Network,
    base_url: &str,
    proxy_cfg: FusionProxyConfig,
) -> Result<FusionClaimResult, String> {
    let clean_addr = validate_flux_address_for_fusion(address, network)?;
    let target_script = address_to_script_pubkey(&clean_addr, network)
        .map_err(|_| "invalid Flux address".to_string())?;

    // Phase 1 (under lock, NO network I/O): verify wallet is unlocked and controls this address.
    {
        let _ssp_lock = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| "ssp vault lock poisoned".to_string())?;
        let wallet_guard = wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        if wallet_guard.is_encrypted() {
            wallet_guard
                .require_unlocked_ref()
                .map_err(|e| e.to_string())?;
        }
        let ssp_owns = SspVaultState::load(data_dir)?
            .filter(|v| v.is_paired_flux())
            .and_then(|v| v.derive_flux_all_addresses(network).ok())
            .is_some_and(|addrs| addrs.iter().any(|a| a.address == clean_addr));
        let wallet_owns = match classify_script_pubkey(&target_script) {
            ScriptType::P2Pkh => wallet_guard.can_spend_script_pubkey(&target_script),
            ScriptType::P2Sh => wallet_guard.has_multisig_fluxnode_signer(&target_script),
            _ => false,
        };
        if !ssp_owns && !wallet_owns {
            return Err(format!(
                "address '{clean_addr}' is not a spendable Standard (t1), multisig (t3), or paired SSP 2-of-2 (t3) address in this wallet"
            ));
        }
    }

    // Phase 2 (NO locks held): fetch fresh challenge phrase from Fusion.
    let (message_phrase, _) = fetch_message_phrase(base_url, proxy_cfg)?;

    // Phase 3 (under `ssp_vault_lock -> wallet`, NO network I/O): sign challenge locally.
    let (payload_json, ownership_kind) = {
        let _ssp_lock = crate::ssp::ssp_vault_lock()
            .lock()
            .map_err(|_| "ssp vault lock poisoned".to_string())?;
        let wallet_guard = wallet
            .lock()
            .map_err(|_| "wallet lock poisoned".to_string())?;
        if wallet_guard.is_encrypted() {
            wallet_guard
                .require_unlocked_ref()
                .map_err(|e| e.to_string())?;
        }

        let ssp_vault = SspVaultState::load_unsealed_with_wallet(data_dir, &wallet_guard)?;
        let ssp_match = ssp_vault
            .as_ref()
            .filter(|v| v.is_paired_flux())
            .and_then(|v| v.derive_flux_all_addresses(network).ok())
            .and_then(|addrs| addrs.into_iter().find(|a| a.address == clean_addr));

        if let Some(ssp_addr) = ssp_match {
            let vault = ssp_vault.as_ref().expect("checked above");
            let (mut sk, pk) =
                vault.flux_signing_key(ssp_addr.type_index, ssp_addr.address_index)?;
            let signature = sign_flux_message(&message_phrase, &sk);
            sk.non_secure_erase();
            let flux_id = vault.external_flux_id()?;
            let body = json!({
                "address": clean_addr,
                "message": message_phrase,
                "signature": signature,
                "redeemScript": hex_encode(&ssp_addr.redeem_script),
                "publicKey": hex_encode(&pk),
                "fluxid": flux_id,
            });
            (body, "ssp_multisig".to_string())
        } else if classify_script_pubkey(&target_script) == ScriptType::P2Sh {
            let (mut sk, pk_bytes, redeem_script) = wallet_guard
                .signing_key_and_redeem_script_for_p2sh_multisig(&target_script)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!("wallet has no signing key for P2SH multisig address '{clean_addr}'")
                })?;
            let signature = sign_flux_message(&message_phrase, &sk);
            sk.non_secure_erase();
            let body = json!({
                "address": clean_addr,
                "message": message_phrase,
                "signature": signature,
                "redeemScript": hex_encode(&redeem_script),
                "publicKey": hex_encode(&pk_bytes),
            });
            (body, "standard_p2sh".to_string())
        } else {
            let sig_bytes = wallet_guard
                .sign_message(&clean_addr, message_phrase.as_bytes())
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!("wallet has no private key for Standard address '{clean_addr}'")
                })?;
            let signature = BASE64_STANDARD.encode(sig_bytes);
            // M5/M7: Never attach an SSP FluxID or unsignable ZelID to Standard t1 claims.
            let body = json!({
                "address": clean_addr,
                "message": message_phrase,
                "signature": signature,
            });
            (body, "standard_p2pkh".to_string())
        }
    };

    // Phase 4 (NO locks held): POST signed claim to Fusion.
    let body_bytes = serde_json::to_vec(&payload_json)
        .map_err(|e| format!("failed serializing Fusion multiclaim payload: {e}"))?;
    let (status, resp_body, via_proxy) = fusion_http_request(
        base_url,
        "/coinbase/multiclaim",
        "POST",
        &[],
        Some(&body_bytes),
        proxy_cfg,
    )?;

    let parsed: Value = serde_json::from_slice(&resp_body).map_err(|_| {
        format!(
            "Fusion multiclaim returned non-JSON response (HTTP {status}): {}",
            sanitize_error_snippet(&String::from_utf8_lossy(&resp_body))
        )
    })?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Fusion claim rejected (HTTP {status}): {}",
            extract_fusion_error(&parsed)
        ));
    }
    let api_status = parsed.get("status").and_then(|s| s.as_str()).unwrap_or("");
    if !api_status.eq_ignore_ascii_case("success") {
        return Err(format!(
            "Fusion claim error: {}",
            extract_fusion_error(&parsed)
        ));
    }
    let raw_txid = parsed
        .get("data")
        .and_then(|d| {
            d.as_str()
                .or_else(|| d.get("txid").and_then(|t| t.as_str()))
        })
        .ok_or_else(|| "Fusion claim succeeded without returning a txid".to_string())?;
    let (_, txid) = parse_strict_txid_hex(raw_txid).map_err(|_| {
        format!(
            "Fusion claim returned an invalid txid '{}'",
            sanitize_error_snippet(raw_txid)
        )
    })?;

    Ok(FusionClaimResult {
        address: clean_addr,
        txid,
        ownership_kind,
        via_tor_or_proxy: via_proxy,
    })
}

/// Fetches recent claimed Parallel Asset payouts for `address` via
/// `GET {base_url}/coinbase/claimed?address={address}`.
pub fn fetch_claimed_history(
    address: &str,
    network: Network,
    base_url: &str,
    proxy_cfg: FusionProxyConfig,
) -> Result<(Vec<FusionClaimHistoryEntry>, bool), String> {
    let clean_addr = validate_flux_address_for_fusion(address, network)?;
    let endpoint = format!("/coinbase/claimed?address={clean_addr}");
    let (status, body, via_proxy) =
        fusion_http_request(base_url, &endpoint, "GET", &[], None, proxy_cfg)?;
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| {
        format!(
            "Fusion claimed history returned non-JSON response (HTTP {status}): {}",
            sanitize_error_snippet(&String::from_utf8_lossy(&body))
        )
    })?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Fusion claimed history failed (HTTP {status}): {}",
            extract_fusion_error(&parsed)
        ));
    }
    let api_status = parsed.get("status").and_then(|s| s.as_str()).unwrap_or("");
    if !api_status.eq_ignore_ascii_case("success") {
        return Err(format!(
            "Fusion claimed history error: {}",
            extract_fusion_error(&parsed)
        ));
    }

    let mut entries = Vec::new();
    if let Some(arr) = parsed.get("data").and_then(|d| d.as_array()) {
        for item in arr.iter().take(50) {
            let txid = item
                .get("txid")
                .or_else(|| item.get("hash"))
                .and_then(|v| v.as_str())
                .map(sanitize_error_snippet)
                .unwrap_or_default();
            let chain = item
                .get("chain")
                .or_else(|| item.get("asset"))
                .and_then(|v| v.as_str())
                .map(sanitize_error_snippet)
                .unwrap_or_else(|| "flux".to_string());
            let amount_flux = json_number_as_nonneg_flux(
                item.get("amount")
                    .or_else(|| item.get("totalReward"))
                    .or_else(|| item.get("reward")),
            )
            .unwrap_or(0.0);
            let status_str = item
                .get("status")
                .and_then(|v| v.as_str())
                .map(sanitize_error_snippet)
                .unwrap_or_else(|| "claimed".to_string());
            let timestamp = item
                .get("timestamp")
                .or_else(|| item.get("time"))
                .and_then(|v| v.as_u64());
            entries.push(FusionClaimHistoryEntry {
                txid,
                chain,
                amount_flux,
                status: status_str,
                timestamp,
            });
        }
    }
    Ok((entries, via_proxy))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    use fluxd_script::message::recover_signed_message_pubkey;

    fn spawn_mock_fusion_server(
        expected_addr: String,
    ) -> (String, thread::JoinHandle<Option<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let handle = thread::spawn(move || {
            let mut captured_claim: Option<Value> = None;
            // Serve up to 3 requests: multiavailable -> messagephrase -> multiclaim.
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = match sock.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_len {
                            break;
                        }
                    }
                }
                let head_str = String::from_utf8_lossy(&buf[..header_end.unwrap_or(buf.len())]);
                let first_line = head_str.lines().next().unwrap_or("");
                let resp_json = if first_line.starts_with("GET /coinbase/multiavailable/") {
                    json!({
                        "status": "success",
                        "data": {
                            "address": expected_addr,
                            "totalClaim": 42.5,
                            "totalMiningFees": 0.1,
                            "totalSwapFees": 1.4,
                            "totalFee": 1.5,
                            "totalReward": 41.0
                        }
                    })
                    .to_string()
                } else if first_line.starts_with("GET /messagephrase") {
                    json!({
                        "status": "success",
                        "data": "1733900000000fluxfusionclaimtest"
                    })
                    .to_string()
                } else if first_line.starts_with("POST /coinbase/multiclaim") {
                    if let Some(end) = header_end {
                        if let Ok(val) =
                            serde_json::from_slice::<Value>(&buf[end..end + content_len])
                        {
                            captured_claim = Some(val);
                        }
                    }
                    json!({
                        "status": "success",
                        "data": "ab".repeat(32)
                    })
                    .to_string()
                } else {
                    json!({"status": "error", "data": {"message": "not found"}}).to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = sock.write_all(resp.as_bytes());
            }
            captured_claim
        });
        (base_url, handle)
    }

    #[test]
    fn url_validation_enforces_https_and_rejects_bad_schemes() {
        assert!(validate_fusion_api_url("https://fusion.runonflux.io").is_ok());
        assert!(validate_fusion_api_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_fusion_api_url("http://[::1]:8080").is_ok());
        assert!(validate_fusion_api_url("http://fusion.runonflux.io").is_err());
        assert!(validate_fusion_api_url("https://user@fusion.runonflux.io").is_err());
        assert!(validate_fusion_api_url("ftp://fusion.runonflux.io").is_err());
        assert!(validate_fusion_challenge_phrase("1733900000000abc").is_ok());
        assert!(validate_fusion_challenge_phrase("bad\nline").is_err());
        assert!(validate_fusion_challenge_phrase("Please send 1000 FLUX to attacker").is_err());
        assert!(validate_fusion_challenge_phrase("1733900000000").is_err());
        assert!(validate_fusion_challenge_phrase("0000000000001abc").is_err());
        assert!(validate_fusion_challenge_phrase("").is_err());
    }

    fn temp_test_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fluxd-fusion-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fusion_check_and_claim_roundtrip_standard_p2pkh_verifies_zelcash_signature() {
        let dir = temp_test_dir("p2pkh");
        let mut w = Wallet::load_or_create(&dir, Network::Mainnet).unwrap();
        let addr = w.generate_new_address(true).unwrap();
        let wallet = Mutex::new(w);

        let (base_url, handle) = spawn_mock_fusion_server(addr.clone());
        let proxy = FusionProxyConfig {
            proxy: None,
            require_rfc1929_tor: false,
        };

        let quote =
            check_pa_available(&addr, None, Network::Mainnet, &base_url, proxy).expect("quote");
        assert_eq!(quote.total_claim_zat, 42 * COIN + COIN / 2);
        assert_eq!(quote.total_fee_zat, COIN + COIN / 2);
        assert_eq!(quote.total_reward_zat, 41 * COIN);
        assert!(quote.is_claimable());

        let result = claim_pa_native_flux(&wallet, &dir, &addr, Network::Mainnet, &base_url, proxy)
            .expect("claim");
        assert_eq!(result.txid, "ab".repeat(32));
        assert_eq!(result.ownership_kind, "standard_p2pkh");

        let captured = handle.join().unwrap().expect("captured multiclaim body");
        assert_eq!(captured["address"].as_str(), Some(addr.as_str()));
        assert!(
            captured.get("zelid").is_none() && captured.get("fluxid").is_none(),
            "M5/M7: Standard t1 claim must NOT attach zelid or SSP fluxid"
        );
        let msg = captured["message"].as_str().unwrap();
        let sig_b64 = captured["signature"].as_str().unwrap();
        let sig_bytes = BASE64_STANDARD.decode(sig_b64).unwrap();
        let recovered = recover_signed_message_pubkey(&sig_bytes, msg.as_bytes())
            .expect("recover zelcash message signature");
        let expected_spk = address_to_script_pubkey(&addr, Network::Mainnet).unwrap();
        let h = fluxd_primitives::hash::hash160(&recovered);
        let mut rec_spk = vec![0x76, 0xa9, 0x14];
        rec_spk.extend_from_slice(&h);
        rec_spk.extend_from_slice(&[0x88, 0xac]);
        assert_eq!(
            rec_spk, expected_spk,
            "Fusion claim signature must verify against Zelcash Signed Message magic"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fusion_check_and_claim_roundtrip_ssp_multisig_sends_redeem_script_and_pubkey() {
        let dir = temp_test_dir("ssp");
        let w = Wallet::load_or_create(&dir, Network::Mainnet).unwrap();

        let mut ssp = SspVaultState::from_seed(&[0x11; 32], None).unwrap();
        let phone = SspVaultState::from_seed(&[0x22; 32], None).unwrap();
        ssp.pair_btc_key_xpub(&phone.wallet_btc_xpub).unwrap();
        let addr0 = ssp
            .pair_flux_key_xpub(&phone.wallet_flux_xpub, Network::Mainnet)
            .unwrap();
        ssp.save_with_wallet(&dir, &w).unwrap();
        let expected_flux_id = ssp.external_flux_id().unwrap();
        let (_, expected_half1_pk) = ssp.flux_signing_key(0, 0).unwrap();

        let wallet = Mutex::new(w);
        let (base_url, handle) = spawn_mock_fusion_server(addr0.address.clone());
        let proxy = FusionProxyConfig {
            proxy: None,
            require_rfc1929_tor: false,
        };

        let quote = check_pa_available(
            &addr0.address,
            Some(&expected_flux_id),
            Network::Mainnet,
            &base_url,
            proxy,
        )
        .expect("ssp quote");
        assert!(quote.is_claimable());

        let result = claim_pa_native_flux(
            &wallet,
            &dir,
            &addr0.address,
            Network::Mainnet,
            &base_url,
            proxy,
        )
        .expect("ssp claim");
        assert_eq!(result.ownership_kind, "ssp_multisig");

        let captured = handle
            .join()
            .unwrap()
            .expect("captured ssp multiclaim body");
        assert_eq!(captured["address"].as_str(), Some(addr0.address.as_str()));
        assert_eq!(
            captured["redeemScript"].as_str(),
            Some(hex_encode(&addr0.redeem_script).as_str())
        );
        assert_eq!(
            captured["publicKey"].as_str(),
            Some(hex_encode(&expected_half1_pk).as_str())
        );
        assert_eq!(captured["fluxid"].as_str(), Some(expected_flux_id.as_str()));
        let msg = captured["message"].as_str().unwrap();
        let sig_bytes = BASE64_STANDARD
            .decode(captured["signature"].as_str().unwrap())
            .unwrap();
        let recovered = recover_signed_message_pubkey(&sig_bytes, msg.as_bytes())
            .expect("recover ssp half-1 signature");
        assert_eq!(recovered.as_slice(), expected_half1_pk.as_slice());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fusion_fails_closed_under_tor_when_socks5_refuses_rfc1929() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 4];
                let _ = sock.read(&mut buf);
                // Reply with NO_AUTH (0x00), violating `--tor` RFC 1929 requirement.
                let _ = sock.write_all(&[0x05, 0x00]);
            }
        });
        let proxy = FusionProxyConfig {
            proxy: Some(proxy_addr),
            require_rfc1929_tor: true,
        };
        let err = fetch_message_phrase("https://fusion.runonflux.io", proxy)
            .expect_err("must fail closed when Tor SOCKS5 refuses RFC 1929");
        assert!(err.contains("RFC 1929"));
        let _ = handle.join();
    }

    #[test]
    fn socks5_rejects_nonzero_rsv_and_empty_bind_domain_l6() {
        for (tag, reply) in [
            ("rsv", vec![0x05u8, 0x00, 0x01, 0x01, 0, 0, 0, 0, 0, 0]),
            ("empty_domain", vec![0x05u8, 0x00, 0x00, 0x03, 0x00, 0, 0]),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let proxy_addr = listener.local_addr().unwrap();
            let handle = thread::spawn(move || {
                if let Ok((mut sock, _)) = listener.accept() {
                    let mut buf = [0u8; 64];
                    let _ = sock.read(&mut buf);
                    let _ = sock.write_all(&[0x05, 0x00]); // NO_AUTH
                    let _ = sock.read(&mut buf);
                    let _ = sock.write_all(&reply);
                }
            });
            let res = connect_tcp_via_socks5_host(
                proxy_addr,
                "fusion.runonflux.io",
                443,
                false,
                Instant::now() + Duration::from_secs(5),
            );
            assert!(res.is_err(), "SOCKS5 reply case '{tag}' must be rejected");
            let _ = handle.join();
        }
    }
}
