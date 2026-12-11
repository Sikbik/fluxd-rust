//! SSP-Compatible Relay v1 HTTP/HTTPS Client & Built-In Pure-Rust Self-Hosted Relay Server.
//!
//! Independent clean-room Rust implementation wire-compatible with the SSP Relay v1 protocol
//! (not affiliated with or endorsed by InFlux Technologies Limited):
//! - Client supports the third-party public relay (`https://relay.sspwallet.io`), any custom
//!   self-hosted relay URL, or the built-in pure-Rust relay (`--ssp-relay-server`).
//! - Implements RA-4 Bitcoin signed-message authentication (`x-ssp-signature`, `x-ssp-message`,
//!   `x-ssp-publickey`, `x-ssp-witnessscript` on GETs; body auth envelope on POSTs).
//! - Built-in relay server runs purely in-memory on Tokio with 15-minute TTL records,
//!   bounded request sizes (256 KiB), RA-4 signature verification, and live-sync takeover protection.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream as StdTcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fluxd_consensus::params::Network;
use fluxd_primitives::hash::sha256;
use rand::RngCore;
use secp256k1::SecretKey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};

use crate::ssp::{
    btc_p2pkh_address, btc_p2wsh_address, derive_ssp_flux_address, derive_ssp_wk_identity,
    hex_decode, hex_encode, sign_btc_message, ssp_flux_chain_id, verify_btc_message,
    ExtendedPubKey, SspVaultState,
};

pub const RELAY_RECORD_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_RELAY_HTTP_BYTES: usize = 256 * 1024;
const MAX_RELAY_REQUEST_HEADERS_BYTES: usize = 16 * 1024;
const MAX_RELAY_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_RELAY_RESPONSE_HEADERS_BYTES: usize = 16 * 1024;
const MAX_RELAY_STATUS_LINE_BYTES: usize = 4 * 1024;
const RELAY_CLIENT_TIMEOUT_SECS: u64 = 12;
const MAX_RELAY_CONCURRENT_CONNS: usize = 64;
const MAX_RELAY_CONNS_PER_IP: usize = 8;
const MAX_RELAY_CONNS_LOOPBACK: usize = 32;
const MAX_RELAY_SYNC_ENTRIES: usize = 1024;
const MAX_RELAY_ACTION_ENTRIES: usize = 1024;
const MAX_RELAY_SYNC_RECORDS_PER_WALLET: usize = 16;
const MAX_RELAY_NONCES: usize = 8192;
const LOOPBACK_RESERVED_NONCES: usize = 1024;
const MAX_SYNC_ENTRIES_PER_IP: usize = 32;
const MAX_ACTION_ENTRIES_PER_IP: usize = 32;
const MAX_RELAY_STORED_BYTES_PER_IP: usize = 2 * 1024 * 1024;
const MAX_RELAY_STORED_BYTES_LOOPBACK: usize = 8 * 1024 * 1024;
const MAX_RELAY_STORED_BYTES_GLOBAL: usize = 32 * 1024 * 1024;
const MAX_RELAY_CHAIN_LEN: usize = 32;
const MAX_RELAY_IDENTITY_LEN: usize = 128;
const MAX_RELAY_XPUB_LEN: usize = 256;
const MAX_RELAY_SCRIPT_HEX_LEN: usize = 2048;
const MAX_RELAY_SIG_LEN: usize = 256;
const MAX_RELAY_ACTION_NAME_LEN: usize = 64;
const MAX_RELAY_PATH_LEN: usize = 128;
const MAX_RELAY_ACTION_PAYLOAD_LEN: usize = 196 * 1024;
const MAX_RELAY_ACTION_UTXOS: usize = 512;
// TUI polls every 2s across a 10-minute nonce retention window (~300 nonces + action polls),
// so size per-IP nonce quota with >3x headroom for normal operation while bounding abuse.
const MAX_NONCES_PER_IP: usize = 1024;
const MAX_SYNC_ENTRIES_LOOPBACK: usize = 256;
const MAX_ACTION_ENTRIES_LOOPBACK: usize = 256;
const MAX_NONCES_LOOPBACK: usize = 2048;
const MAX_RELAY_ERROR_BODY_CHARS: usize = 256;

fn format_relay_error_body(body: &[u8]) -> String {
    let raw = String::from_utf8_lossy(body);
    let sanitized = crate::p2p::sanitize_terminal_text(&raw);
    let mut chars = sanitized.chars();
    let head: String = chars.by_ref().take(MAX_RELAY_ERROR_BODY_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}
const RELAY_TIMESTAMP_SKEW_MS: u64 = 10 * 60 * 1000;
const RELAY_REQUEST_DEADLINE: Duration = Duration::from_secs(15);
const RELAY_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SspSyncRecord {
    pub chain: String,
    pub wallet_identity: String,
    pub key_xpub: String,
    pub wk_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallet_xpub: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redeem_script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness_script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_xpub_signature: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SspActionUtxo {
    pub txid: String,
    pub vout: u32,
    pub script_pub_key: String,
    pub satoshis: String,
    pub confirmations: u32,
    pub coinbase: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SspActionRecord {
    pub chain: String,
    pub path: String,
    pub wk_identity: String,
    pub action: String,
    pub payload: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utxos: Option<Vec<SspActionUtxo>>,
}

// ---------------------------------------------------------------------------
// RA-4 Bitcoin Signed-Message Relay Authentication Helpers
// ---------------------------------------------------------------------------

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn random_nonce_hex() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

pub fn build_read_auth_headers(
    path: &str,
    identity: &str,
    secret: &SecretKey,
    pubkey: &[u8; 33],
    witness_script_hex: Option<&str>,
) -> Vec<(&'static str, String)> {
    let data_hash = hex_encode(&sha256(format!("GET {path}").as_bytes()));
    let payload = json!({
        "timestamp": now_millis(),
        "action": "read",
        "identity": identity,
        "nonce": random_nonce_hex(),
        "data": data_hash,
    });
    let message = payload.to_string();
    let signature = sign_btc_message(&message, secret);
    let mut headers = vec![
        ("x-ssp-signature", signature),
        ("x-ssp-message", message),
        ("x-ssp-publickey", hex_encode(pubkey)),
    ];
    if let Some(ws) = witness_script_hex {
        if !ws.is_empty() {
            headers.push(("x-ssp-witnessscript", ws.to_string()));
        }
    }
    headers
}

pub fn build_signed_post_body(
    action_kind: &str,
    identity: &str,
    body_without_auth: Value,
    secret: &SecretKey,
    pubkey: &[u8; 33],
    witness_script_hex: Option<&str>,
) -> Result<Value, String> {
    let mut map = body_without_auth
        .as_object()
        .cloned()
        .ok_or_else(|| "relay POST body must be a JSON object".to_string())?;
    let mut hash_map = map.clone();
    hash_map.remove("signature");
    hash_map.remove("message");
    hash_map.remove("publicKey");
    hash_map.remove("witnessScript");
    let body_str = Value::Object(hash_map).to_string();
    let data_hash = hex_encode(&sha256(body_str.as_bytes()));
    let payload = json!({
        "timestamp": now_millis(),
        "action": action_kind,
        "identity": identity,
        "nonce": random_nonce_hex(),
        "data": data_hash,
    });
    let message = payload.to_string();
    let signature = sign_btc_message(&message, secret);

    map.insert("signature".to_string(), Value::String(signature));
    map.insert("message".to_string(), Value::String(message));
    map.insert("publicKey".to_string(), Value::String(hex_encode(pubkey)));
    if let Some(ws) = witness_script_hex {
        if !ws.is_empty() {
            map.insert("witnessScript".to_string(), Value::String(ws.to_string()));
        }
    }
    Ok(Value::Object(map))
}

fn verify_auth_fields(
    expected_identity: &str,
    expected_action: &str,
    expected_data_hash: Option<&str>,
    signature: &str,
    message: &str,
    pubkey_hex: &str,
    witness_script_hex: Option<&str>,
) -> Result<(String, u64, Option<[[u8; 33]; 2]>), String> {
    let parsed: Value =
        serde_json::from_str(message).map_err(|_| "invalid auth message JSON".to_string())?;
    let action = parsed
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "auth message missing action".to_string())?;
    if action != expected_action {
        return Err(format!(
            "auth action mismatch: got {action}, expected {expected_action}"
        ));
    }
    let identity = parsed
        .get("identity")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "auth message missing identity".to_string())?;
    if identity != expected_identity {
        return Err("auth identity mismatch".to_string());
    }
    let nonce = parsed
        .get("nonce")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.len() <= 128)
        .ok_or_else(|| "auth message missing valid nonce".to_string())?
        .to_string();
    let ts = parsed
        .get("timestamp")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| "auth message missing timestamp".to_string())?;
    let now = now_millis();
    if now.abs_diff(ts) > RELAY_TIMESTAMP_SKEW_MS {
        return Err("auth timestamp outside 10-minute window".to_string());
    }
    if let Some(expected_hash) = expected_data_hash {
        let got_hash = parsed
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "auth message missing data hash".to_string())?;
        if got_hash != expected_hash {
            return Err("auth data hash mismatch".to_string());
        }
    }

    let pk_vec = hex_decode(pubkey_hex)?;
    let pubkey: [u8; 33] = pk_vec
        .try_into()
        .map_err(|_| "auth publicKey must be 33 bytes".to_string())?;

    // Verify pubkey binds to `expected_identity` (either P2PKH single-sig or P2WSH 2-of-2 witnessScript).
    let multisig_pubkeys = if expected_identity.starts_with("bc1")
        || expected_identity.starts_with("tb1")
    {
        let ws_hex = witness_script_hex
            .ok_or_else(|| "multisig identity auth requires witnessScript".to_string())?;
        let ws = hex_decode(ws_hex)?;
        let derived = btc_p2wsh_address(&ws)?;
        if derived != expected_identity {
            return Err("witnessScript does not derive wkIdentity".to_string());
        }
        let pubkeys = crate::ssp::parse_2of2_redeem_script(&ws)
            .ok_or_else(|| "witnessScript is not a valid 2-of-2 script".to_string())?;
        if pubkey != pubkeys[0] && pubkey != pubkeys[1] {
            return Err("signer publicKey is not a member of wkIdentity witnessScript".to_string());
        }
        Some(pubkeys)
    } else {
        let derived = btc_p2pkh_address(&pubkey);
        if derived != expected_identity {
            return Err("signer publicKey does not match walletIdentity".to_string());
        }
        None
    };

    verify_btc_message(message, signature, &pubkey)?;
    Ok((nonce, ts, multisig_pubkeys))
}

/// Ensures remote SSP relay URLs use HTTPS (plaintext HTTP is only permitted for loopback),
/// rejects URLs containing userinfo (`@`), whitespace, control characters, malformed hosts, or
/// bracketed IPv6 hosts over HTTPS (which `minreq 3.0.0` misparses as a DNS lookup for `[`).
pub fn validate_relay_url_security(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("SSP relay URL must use https:// (or http:// on loopback only)".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control() || c.is_control())
    {
        return Err("SSP relay URL must not contain whitespace or control characters".to_string());
    }
    let (is_https, after_scheme) = if let Some(rest) = trimmed.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err("SSP relay URL must use https:// (or http:// on loopback only)".to_string());
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("SSP relay URL is missing a host".to_string());
    }
    if authority.contains('@') {
        return Err("SSP relay URL authority must not contain userinfo ('@')".to_string());
    }
    if authority.contains('\\') {
        return Err("SSP relay URL authority must not contain backslashes".to_string());
    }
    let Some((host, _port)) = parse_relay_url_host_port(trimmed) else {
        return Err(format!("invalid SSP relay URL host in '{trimmed}'"));
    };
    if is_https {
        if authority.starts_with('[') || host.contains(':') {
            return Err(format!(
                "refusing bracketed/IPv6 HTTPS SSP relay URL '{trimmed}'; use a DNS hostname or IPv4 address for https:// or http://[::1]:port for local loopback"
            ));
        }
        return Ok(());
    }
    let is_loopback =
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
    if !is_loopback {
        return Err(format!(
            "refusing insecure plaintext http:// SSP relay URL '{trimmed}'; use https:// for remote relays"
        ));
    }
    Ok(())
}

fn parse_relay_url_host_port(url: &str) -> Option<(&str, Option<u16>)> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_ascii_control() || c.is_control())
    {
        return None;
    }
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return None;
    }
    if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let rest = &stripped[end + 1..];
        let port = if !rest.is_empty() {
            let port_str = rest.strip_prefix(':')?;
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(port_str.parse::<u16>().ok()?)
        } else {
            None
        };
        let host = &stripped[..end];
        if host.is_empty() || host.parse::<Ipv6Addr>().is_err() {
            None
        } else {
            Some((host, port))
        }
    } else if let Some((host, port_str)) = authority.split_once(':') {
        // Reject unbracketed IPv6 literals (multiple colons) and invalid ports.
        if host.is_empty()
            || port_str.is_empty()
            || !port_str.bytes().all(|b| b.is_ascii_digit())
            || host.contains('[')
            || host.contains(']')
        {
            None
        } else {
            Some((host, Some(port_str.parse::<u16>().ok()?)))
        }
    } else if authority.contains('[') || authority.contains(']') {
        None
    } else {
        Some((authority, None))
    }
}

/// Parses literal loopback `http://127.0.0.1[:port][/...]` and `http://[::1][:port][/...]`
/// URLs into `(SocketAddr, host_header, request_target)` so loopback requests bypass `minreq`
/// and never perform OS DNS resolution (avoiding `minreq 3.0.0`'s `[::1]` parser bug).
fn parse_literal_loopback_http_target(url: &str) -> Option<(SocketAddr, String, String)> {
    let trimmed = url.trim();
    let after_scheme = trimmed.strip_prefix("http://")?;
    let (host, port_opt) = parse_relay_url_host_port(trimmed)?;
    let port = port_opt.unwrap_or(80);
    let (sock_addr, host_header) = if host == "127.0.0.1" {
        (
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            if port_opt.is_some() {
                format!("127.0.0.1:{port}")
            } else {
                "127.0.0.1".to_string()
            },
        )
    } else if host == "::1" {
        (
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
            if port_opt.is_some() {
                format!("[::1]:{port}")
            } else {
                "[::1]".to_string()
            },
        )
    } else {
        return None;
    };
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let rest = &after_scheme[authority_end..];
    let without_fragment = rest.split('#').next().unwrap_or("");
    let target = if without_fragment.is_empty() {
        "/".to_string()
    } else if without_fragment.starts_with('?') {
        format!("/{without_fragment}")
    } else {
        without_fragment.to_string()
    };
    Some((sock_addr, host_header, target))
}

pub(crate) fn ensure_relay_allowed_under_proxy_with_flag(
    base_url: &str,
    proxy_active: bool,
) -> Result<(), String> {
    if !proxy_active {
        return Ok(());
    }
    let trimmed = base_url.trim();
    if parse_literal_loopback_http_target(trimmed).is_some() {
        return Ok(());
    }
    if trimmed.starts_with("https://") {
        if let Some((host, _)) = parse_relay_url_host_port(trimmed) {
            if host == "127.0.0.1" {
                return Ok(());
            }
        }
    }
    Err("Remote SSP relay is disabled while --tor/--proxy privacy mode is active to prevent clearnet IP/identity correlation and OS DNS leaks; use a local --ssp-relay-server 127.0.0.1:3080 (or http://[::1]:3080) instead.".to_string())
}

/// Prevents clearnet SSP relay connections and OS DNS leaks when `--tor` / `--proxy` privacy
/// mode is active. Only literal IP loopback relay endpoints (`http://127.0.0.1[:port]`,
/// `http://[::1][:port]`, or `https://127.0.0.1[:port]`) are permitted.
pub fn ensure_relay_allowed_under_proxy(base_url: &str) -> Result<(), String> {
    ensure_relay_allowed_under_proxy_with_flag(base_url, crate::configured_p2p_proxy().is_some())
}

// ---------------------------------------------------------------------------
// SSP Relay Client (works with https://relay.sspwallet.io OR custom/local relay)
// ---------------------------------------------------------------------------

fn read_response_body_bounded<R: Read>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(format!(
                        "SSP relay response exceeded maximum size of {max_bytes} bytes"
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("failed reading SSP relay response body: {err}")),
        }
    }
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
            .map_err(|e| format!("failed reading SSP relay {label}: {e}"))?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                return Err(format!(
                    "SSP relay {label} exceeded maximum size of {max_bytes} bytes"
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let n = available.len();
        if buf.len().saturating_add(n) > max_bytes {
            return Err(format!(
                "SSP relay {label} exceeded maximum size of {max_bytes} bytes"
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(n);
    }
    String::from_utf8(buf).map_err(|_| format!("SSP relay {label} is not valid UTF-8"))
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
            .map_err(|_| "SSP relay returned malformed chunked encoding".to_string())?;
        if chunk_len == 0 {
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(format!(
                "SSP relay response exceeded maximum size of {max_bytes} bytes"
            ));
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader
            .read_exact(&mut out[start..])
            .map_err(|e| format!("failed reading SSP relay chunked body: {e}"))?;
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|e| format!("failed reading SSP relay chunk trailer: {e}"))?;
        if &crlf != b"\r\n" {
            return Err("SSP relay returned malformed chunk terminator".to_string());
        }
    }
    Ok(out)
}

fn send_loopback_http_request(
    sock_addr: SocketAddr,
    host_header: &str,
    target: &str,
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), String> {
    let timeout = Duration::from_secs(RELAY_CLIENT_TIMEOUT_SECS);
    let mut stream = StdTcpStream::connect_timeout(&sock_addr, timeout)
        .map_err(|e| format!("SSP relay {method} {url} failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req_buf = Vec::with_capacity(512 + body.map_or(0, |b| b.len()));
    let _ = write!(
        req_buf,
        "{method} {target} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n"
    );
    for (k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err("invalid newline in SSP relay request header".to_string());
        }
        let _ = write!(req_buf, "{k}: {v}\r\n");
    }
    if let Some(payload) = body {
        let _ = write!(req_buf, "Content-Length: {}\r\n\r\n", payload.len());
        req_buf.extend_from_slice(payload);
    } else {
        req_buf.extend_from_slice(b"\r\n");
    }
    stream
        .write_all(&req_buf)
        .map_err(|e| format!("SSP relay {method} {url} write failed: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let status_line = read_line_bounded(&mut reader, MAX_RELAY_STATUS_LINE_BYTES, "status line")?;
    let mut status_parts = status_line.split_whitespace();
    let http_ver = status_parts.next().unwrap_or("");
    if !http_ver.starts_with("HTTP/1.") {
        return Err(format!(
            "SSP relay {method} {url} returned invalid HTTP status line"
        ));
    }
    let status_code = status_parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("SSP relay {method} {url} returned invalid status code"))?;

    let mut total_header_bytes = 0usize;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let line = read_line_bounded(
            &mut reader,
            MAX_RELAY_RESPONSE_HEADERS_BYTES,
            "response header",
        )?;
        if line.is_empty() || line == "\r\n" || line == "\n" {
            break;
        }
        total_header_bytes = total_header_bytes.saturating_add(line.len());
        if total_header_bytes > MAX_RELAY_RESPONSE_HEADERS_BYTES {
            return Err(format!(
                "SSP relay response headers exceeded maximum size of {MAX_RELAY_RESPONSE_HEADERS_BYTES} bytes"
            ));
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                let parsed = val
                    .parse::<usize>()
                    .map_err(|_| "SSP relay returned invalid Content-Length header".to_string())?;
                if parsed > MAX_RELAY_RESPONSE_BYTES {
                    return Err(format!(
                        "SSP relay response Content-Length ({parsed}) exceeded maximum size of {MAX_RELAY_RESPONSE_BYTES} bytes"
                    ));
                }
                content_length = Some(parsed);
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    if (300..=399).contains(&status_code) || status_code == 204 {
        return Ok((status_code, Vec::new()));
    }
    let resp_body = if chunked {
        read_chunked_body_bounded(&mut reader, MAX_RELAY_RESPONSE_BYTES)?
    } else if let Some(cl) = content_length {
        let mut exact = vec![0u8; cl];
        reader
            .read_exact(&mut exact)
            .map_err(|e| format!("failed reading SSP relay response body: {e}"))?;
        exact
    } else {
        read_response_body_bounded(&mut reader, MAX_RELAY_RESPONSE_BYTES)?
    };
    Ok((status_code, resp_body))
}

fn send_relay_http_request(
    method: &str,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), String> {
    if let Some((sock_addr, host_header, target)) = parse_literal_loopback_http_target(url) {
        return send_loopback_http_request(
            sock_addr,
            &host_header,
            &target,
            method,
            url,
            headers,
            body,
        );
    }
    // Defensive guard against minreq 3.0.0's `[::1]` URL parser differential: never pass a
    // bracketed or colon-containing IPv6 authority into minreq where it would DNS-query `[`.
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('[') || authority.contains(']') || authority.matches(':').count() > 1 {
        return Err(format!(
            "refusing to route IPv6/bracketed authority '{authority}' through minreq HTTP client"
        ));
    }
    let mut req = match method {
        "GET" => minreq::get(url),
        "POST" => minreq::post(url),
        other => return Err(format!("unsupported SSP relay HTTP method '{other}'")),
    };
    for (k, v) in headers {
        req = req.with_header(*k, v.as_str());
    }
    if let Some(payload) = body {
        req = req.with_body(payload.to_vec());
    }
    send_relay_request_bounded(req, method, url)
}

fn send_relay_request_bounded(
    req: minreq::Request,
    method: &str,
    url: &str,
) -> Result<(u16, Vec<u8>), String> {
    let mut resp = req
        .with_timeout(RELAY_CLIENT_TIMEOUT_SECS)
        .with_follow_redirects(false)
        .with_max_redirects(0)
        .with_max_headers_size(Some(MAX_RELAY_RESPONSE_HEADERS_BYTES))
        .with_max_status_line_length(Some(MAX_RELAY_STATUS_LINE_BYTES))
        .send_lazy()
        .map_err(|e| format!("SSP relay {method} {url} failed: {e}"))?;
    let status_code = resp.status_code;
    if (300..=399).contains(&status_code) || status_code == 204 {
        return Ok((status_code, Vec::new()));
    }
    if let Some((_, cl_str)) = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        if let Ok(cl) = cl_str.trim().parse::<usize>() {
            if cl > MAX_RELAY_RESPONSE_BYTES {
                return Err(format!(
                    "SSP relay response Content-Length ({cl}) exceeded maximum size of {MAX_RELAY_RESPONSE_BYTES} bytes"
                ));
            }
        }
    }
    let body = read_response_body_bounded(&mut resp, MAX_RELAY_RESPONSE_BYTES)?;
    Ok((status_code, body))
}

pub struct SspRelayClient {
    base_url: String,
}

impl SspRelayClient {
    pub fn new(base_url: &str) -> Self {
        let trimmed = base_url.trim().trim_end_matches('/');
        let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
        Self {
            base_url: normalized,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Polls `GET /v1/sync/<walletIdentity>` with RA-4 signed read headers.
    /// Returns all pending sync records posted by SSP Key (empty if 404/none).
    pub fn poll_sync(&self, vault: &SspVaultState) -> Result<Vec<SspSyncRecord>, String> {
        ensure_relay_allowed_under_proxy(&self.base_url)?;
        validate_relay_url_security(&self.base_url)?;
        let path = format!("/v1/sync/{}", vault.wallet_identity);
        let url = format!("{}{}", self.base_url, path);
        let (sk, pk) = vault.identity_signing_key()?;
        let headers = build_read_auth_headers(&path, &vault.wallet_identity, &sk, &pk, None);
        let (status_code, body) = send_relay_http_request("GET", &url, &headers, None)?;

        if status_code == 404 {
            return Ok(Vec::new());
        }
        if !(200..300).contains(&status_code) {
            return Err(format!(
                "SSP relay GET {path} returned HTTP {status_code}: {}",
                format_relay_error_body(&body)
            ));
        }
        let text = std::str::from_utf8(&body)
            .map_err(|_| "SSP relay returned non-UTF-8 body".to_string())?;
        let val: Value =
            serde_json::from_str(text).map_err(|e| format!("invalid relay JSON: {e}"))?;

        // `ssp-relay` wraps responses in `{ status, data }` or returns record/array directly.
        let inner = val.get("data").unwrap_or(&val);
        if inner.is_null() {
            return Ok(Vec::new());
        }
        if let Some(arr) = inner.as_array() {
            let mut out = Vec::new();
            for item in arr {
                if let Ok(rec) = serde_json::from_value::<SspSyncRecord>(item.clone()) {
                    out.push(rec);
                }
            }
            return Ok(out);
        }
        if let Ok(rec) = serde_json::from_value::<SspSyncRecord>(inner.clone()) {
            return Ok(vec![rec]);
        }
        Ok(Vec::new())
    }

    /// Posts a sync record to `POST /v1/sync` (used for testing & bilateral relay sync).
    pub fn post_sync(
        &self,
        record: &SspSyncRecord,
        secret: &SecretKey,
        pubkey: &[u8; 33],
        witness_script_hex: Option<&str>,
    ) -> Result<(), String> {
        ensure_relay_allowed_under_proxy(&self.base_url)?;
        validate_relay_url_security(&self.base_url)?;
        let url = format!("{}/v1/sync", self.base_url);
        let mut record = record.clone();
        if record
            .key_xpub_signature
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
            && !record.key_xpub.is_empty()
        {
            record.key_xpub_signature = Some(sign_btc_message(&record.key_xpub, secret));
        }
        let raw = serde_json::to_value(&record).map_err(|e| e.to_string())?;
        let signed = build_signed_post_body(
            "sync",
            &record.wk_identity,
            raw,
            secret,
            pubkey,
            witness_script_hex,
        )?;
        let payload_str = signed.to_string();
        let headers = [("content-type", "application/json".to_string())];
        let (status_code, body) =
            send_relay_http_request("POST", &url, &headers, Some(payload_str.as_bytes()))?;
        if !(200..300).contains(&status_code) {
            return Err(format!(
                "SSP relay POST /v1/sync returned HTTP {status_code}: {}",
                format_relay_error_body(&body)
            ));
        }
        Ok(())
    }

    /// Posts a cosigning action (e.g. partially signed Flux tx or `chainsyncrequest`) to `POST /v1/action`.
    pub fn post_action(
        &self,
        vault: &SspVaultState,
        action: &SspActionRecord,
    ) -> Result<(), String> {
        ensure_relay_allowed_under_proxy(&self.base_url)?;
        validate_relay_url_security(&self.base_url)?;
        let wk_id = vault
            .wk_identity
            .as_deref()
            .ok_or_else(|| "SSP wallet is not yet paired with SSP Key".to_string())?;
        let ws_hex = vault.wk_witness_script_hex.as_deref();
        let (sk, pk) = vault.identity_signing_key()?;
        let raw = serde_json::to_value(action).map_err(|e| e.to_string())?;
        let signed = build_signed_post_body("action", wk_id, raw, &sk, &pk, ws_hex)?;

        let url = format!("{}/v1/action", self.base_url);
        let payload_str = signed.to_string();
        let headers = [("content-type", "application/json".to_string())];
        let (status_code, body) =
            send_relay_http_request("POST", &url, &headers, Some(payload_str.as_bytes()))?;
        if !(200..300).contains(&status_code) {
            return Err(format!(
                "SSP relay POST /v1/action returned HTTP {status_code}: {}",
                format_relay_error_body(&body)
            ));
        }
        Ok(())
    }

    /// Sends a one-tap `chainsyncrequest` for Flux to an already-paired SSP Key phone.
    pub fn request_flux_chain_sync(
        &self,
        vault: &SspVaultState,
        network: Network,
    ) -> Result<(), String> {
        let wk_id = vault
            .wk_identity
            .as_deref()
            .ok_or_else(|| "SSP identity must be paired before requesting Flux sync".to_string())?;
        let chain = ssp_flux_chain_id(network);
        let payload = json!({
            "version": 1,
            "chains": [{
                "chain": chain,
                "xpubWallet": vault.wallet_flux_xpub,
            }]
        })
        .to_string();
        let action = SspActionRecord {
            chain: "btc".to_string(),
            path: String::new(),
            wk_identity: wk_id.to_string(),
            action: "chainsyncrequest".to_string(),
            payload,
            utxos: None,
        };
        self.post_action(vault, &action)
    }

    /// Polls `GET /v1/action/<wkIdentity>` with RA-4 signed headers.
    pub fn poll_action(&self, vault: &SspVaultState) -> Result<Option<SspActionRecord>, String> {
        ensure_relay_allowed_under_proxy(&self.base_url)?;
        validate_relay_url_security(&self.base_url)?;
        let wk_id = vault
            .wk_identity
            .as_deref()
            .ok_or_else(|| "SSP wallet is not yet paired with SSP Key".to_string())?;
        let path = format!("/v1/action/{wk_id}");
        let url = format!("{}{}", self.base_url, path);
        let (sk, pk) = vault.identity_signing_key()?;
        let headers = build_read_auth_headers(
            &path,
            wk_id,
            &sk,
            &pk,
            vault.wk_witness_script_hex.as_deref(),
        );
        let (status_code, body) = send_relay_http_request("GET", &url, &headers, None)?;

        if status_code == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&status_code) {
            return Err(format!(
                "SSP relay GET {path} returned HTTP {status_code}: {}",
                format_relay_error_body(&body)
            ));
        }
        let text = std::str::from_utf8(&body)
            .map_err(|_| "SSP relay returned non-UTF-8 body".to_string())?;
        let val: Value =
            serde_json::from_str(text).map_err(|e| format!("invalid relay JSON: {e}"))?;
        let inner = val.get("data").unwrap_or(&val);
        if inner.is_null() {
            return Ok(None);
        }
        let rec: SspActionRecord = serde_json::from_value(inner.clone())
            .map_err(|e| format!("unexpected action record shape: {e}"))?;
        Ok(Some(rec))
    }
}

/// High-level interpretation of an SSP Relay `/v1/action/<wkIdentity>` response
/// while waiting for SSP Key phone approval on an outbound `"tx"` action.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SspTxActionOutcome {
    /// Still waiting for the user to tap Approve/Reject on their phone.
    Pending,
    /// Phone approved and already broadcast the transaction (64-char hex txid).
    ApprovedTxid(String),
    /// Phone / co-signer returned a fully signed raw transaction hex to broadcast locally.
    ApprovedRawTx(Vec<u8>),
    /// User rejected the transaction in SSP Key.
    Rejected(String),
}

/// Classifies an SSP Relay action record returned from `GET /v1/action/<wkIdentity>`.
pub fn classify_tx_action_response(rec: &SspActionRecord) -> SspTxActionOutcome {
    let action = rec.action.trim().to_ascii_lowercase();
    let payload = rec.payload.trim();
    match action.as_str() {
        "txrejected" => {
            let cleaned = format_relay_error_body(payload.as_bytes());
            let reason = if cleaned.is_empty() {
                "Rejected on SSP Key phone".to_string()
            } else {
                format!("Rejected on SSP Key phone: {cleaned}")
            };
            SspTxActionOutcome::Rejected(reason)
        }
        "txid" | "txsigned" | "signedtx" => {
            let clean = payload.strip_prefix("0x").unwrap_or(payload);
            if clean.len() == 64 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
                return SspTxActionOutcome::ApprovedTxid(clean.to_ascii_lowercase());
            }
            if clean.len() > 64 {
                if let Ok(raw) = hex_decode(clean) {
                    if fluxd_primitives::transaction::Transaction::consensus_decode(&raw).is_ok() {
                        return SspTxActionOutcome::ApprovedRawTx(raw);
                    }
                }
            }
            // Some clients wrap `{ "txid": "..." }` or `{ "hex": "..." }` in JSON payload.
            if let Ok(val) = serde_json::from_str::<Value>(payload) {
                if let Some(hex) = val
                    .get("hex")
                    .or_else(|| val.get("rawtx"))
                    .and_then(|v| v.as_str())
                {
                    if let Ok(raw) = hex_decode(hex) {
                        if fluxd_primitives::transaction::Transaction::consensus_decode(&raw)
                            .is_ok()
                        {
                            return SspTxActionOutcome::ApprovedRawTx(raw);
                        }
                    }
                }
                if let Some(txid) = val.get("txid").and_then(|v| v.as_str()) {
                    if txid.len() == 64 && txid.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return SspTxActionOutcome::ApprovedTxid(txid.to_ascii_lowercase());
                    }
                }
            }
            SspTxActionOutcome::Pending
        }
        _ => SspTxActionOutcome::Pending,
    }
}

#[derive(Clone, Debug, Default)]
pub struct SspSyncPollOutcome {
    pub fetched_records: usize,
    pub paired_btc_now: bool,
    pub paired_flux_now: bool,
    pub requested_flux_one_tap: bool,
    pub changed: bool,
    /// Newly paired `wkIdentity` (`bc1q...`) fingerprint when BTC identity pairing completes in
    /// this poll. Initial BTC relay pairing is trust-on-first-use (TOFU); operators should verify
    /// this fingerprint out-of-band against their SSP Key phone before funding addresses.
    pub paired_wk_identity: Option<String>,
    /// True when BTC identity is paired via relay TOFU and awaits explicit operator verification
    /// of `wkIdentity` before Flux cosigner pairing or receive address derivation can proceed.
    pub awaiting_wk_confirmation: bool,
    /// Newly paired Flux 2-of-2 address #0 (`t3...`) when Pass-2 Flux sync completes in this poll.
    /// Operators must confirm this address matches SSP Key out-of-band before receiving or
    /// spending funds so a compromised relay cannot substitute another chain's signed xpub.
    pub paired_flux_address_0: Option<String>,
    /// True when Flux cosigner xpub was learned via Pass-2 relay sync and awaits explicit
    /// operator confirmation of Flux 2-of-2 address #0.
    pub awaiting_flux_confirmation: bool,
}

/// Polls `GET /v1/sync/<walletIdentity>`, applies any newly paired BTC/Flux xpubs,
/// and optionally triggers a one-tap `chainsyncrequest` on the phone as soon as BTC
/// identity pairing completes so the user doesn't have to scan a second QR code.
pub fn poll_and_apply_ssp_sync(
    vault: &mut SspVaultState,
    network: Network,
    auto_request_flux: bool,
) -> Result<SspSyncPollOutcome, String> {
    let client = SspRelayClient::new(&vault.relay_url);
    let records = client.poll_sync(vault)?;
    let mut out = SspSyncPollOutcome {
        fetched_records: records.len(),
        ..Default::default()
    };

    let had_btc = vault.is_paired_identity();
    let had_flux_key = vault.key_flux_xpub.is_some();
    let flux_chain = ssp_flux_chain_id(network);

    // Pass 1: apply BTC identity pairing first so Flux records can be cryptographically bound
    // to the paired BTC cosigner identity. Initial BTC relay pairing is TOFU; verify all record
    // commitments locally before mutating `vault` and surface the paired `wkIdentity` fingerprint.
    for rec in &records {
        if rec.chain.eq_ignore_ascii_case("btc") && !rec.key_xpub.is_empty() {
            // Never allow relay responses to overwrite an already-established BTC cosigner pairing.
            if vault.key_btc_xpub.is_some() {
                continue;
            }
            if rec.wallet_identity != vault.wallet_identity {
                log_warn!(
                    "SSP relay BTC sync record rejected: walletIdentity mismatch with local vault"
                );
                continue;
            }
            let Ok(w_xpub) = ExtendedPubKey::from_base58(&vault.wallet_btc_xpub) else {
                continue;
            };
            let Ok(k_xpub) = ExtendedPubKey::from_base58(&rec.key_xpub) else {
                continue;
            };
            let Ok((expected_wk_identity, expected_witness_script)) =
                derive_ssp_wk_identity(&w_xpub, &k_xpub)
            else {
                continue;
            };
            if rec.wk_identity != expected_wk_identity {
                log_warn!(
                    "SSP relay BTC sync record rejected: wkIdentity mismatch with locally derived multisig identity"
                );
                continue;
            }
            let expected_witness_script_hex = hex_encode(&expected_witness_script);
            if let Some(ws) = rec.witness_script.as_deref() {
                if !ws.trim().eq_ignore_ascii_case(&expected_witness_script_hex) {
                    log_warn!(
                        "SSP relay BTC sync record rejected: witnessScript mismatch with locally derived 2-of-2 script"
                    );
                    continue;
                }
            }
            // Note: a self-signed `key_xpub_signature` on Pass 1 is only an integrity check so
            // corrupted records fail cleanly; it does NOT authenticate the cosigner against an
            // untrusted relay (operators must verify `paired_wk_identity` against their phone).
            if let Some(sig) = rec
                .key_xpub_signature
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let Ok(k_id_pub) = k_xpub.derive_child(10).and_then(|c| c.derive_child(0)) else {
                    continue;
                };
                if verify_btc_message(&rec.key_xpub, sig, &k_id_pub.pubkey).is_err() {
                    log_warn!(
                        "SSP relay BTC sync record rejected: corrupted keyXpubSignature integrity check"
                    );
                    continue;
                }
            }
            if let Ok(paired_wk) = vault.pair_btc_key_xpub_tofu(&rec.key_xpub) {
                log_info!(
                    "SSP BTC identity paired via relay (TOFU): verify wkIdentity fingerprint {paired_wk} matches your SSP Key phone before confirming Flux pairing"
                );
                out.changed = true;
            }
        }
    }

    // Pass 2: apply Flux cosigner pairing ONLY after BTC identity pairing is established AND
    // the operator has confirmed the TOFU `wkIdentity` fingerprint, strictly verifying
    // `walletIdentity`, `wkIdentity`, optional `witnessScript`, cross-chain xpub separation,
    // and a valid `keyXpubSignature` signed by the paired BTC key identity.
    for rec in &records {
        if (rec.chain.eq_ignore_ascii_case(flux_chain) || rec.chain.eq_ignore_ascii_case("flux"))
            && !rec.key_xpub.is_empty()
        {
            // Never allow relay responses to overwrite an already-established Flux cosigner pairing.
            if vault.key_flux_xpub.is_some() {
                continue;
            }
            let Some(key_btc_str) = vault.key_btc_xpub.as_deref() else {
                log_warn!(
                    "SSP relay Flux sync record skipped: BTC identity must be paired before Flux cosigner pairing"
                );
                continue;
            };
            if !vault.wk_identity_confirmed {
                log_info!(
                    "SSP relay Flux sync record waiting: operator must confirm TOFU wkIdentity fingerprint before accepting Flux cosigner"
                );
                continue;
            }
            let Ok(k_btc) = ExtendedPubKey::from_base58(key_btc_str) else {
                continue;
            };
            let Ok(rec_flux_xpub) = ExtendedPubKey::from_base58(&rec.key_xpub) else {
                log_warn!("SSP relay Flux sync record rejected: invalid Flux keyXpub encoding");
                continue;
            };
            // Compare decoded pubkey + chain code rather than raw Base58 strings so SLIP-132
            // version-prefix re-encodings (e.g. Zpub/ypub/xpub) of the paired BTC identity key
            // cannot bypass cross-chain separation. Note: SSP's upstream `keyXpubSignature` signs
            // only the xpub string without a chain-name domain separator, which is protocol-inherent.
            if rec_flux_xpub.pubkey == k_btc.pubkey && rec_flux_xpub.chain_code == k_btc.chain_code
            {
                log_warn!(
                    "SSP relay Flux sync record rejected: Flux keyXpub matches paired BTC identity key material"
                );
                continue;
            }
            let Some(expected_wk) = vault.wk_identity.as_deref() else {
                continue;
            };
            if rec.wallet_identity != vault.wallet_identity {
                log_warn!(
                    "SSP relay Flux sync record rejected: walletIdentity mismatch with local vault"
                );
                continue;
            }
            if rec.wk_identity != expected_wk {
                log_warn!(
                    "SSP relay Flux sync record rejected: wkIdentity mismatch with paired vault"
                );
                continue;
            }
            if let Some(ws) = rec.witness_script.as_deref() {
                if let Some(expected_ws) = vault.wk_witness_script_hex.as_deref() {
                    if !ws.trim().eq_ignore_ascii_case(expected_ws) {
                        log_warn!(
                            "SSP relay Flux sync record rejected: witnessScript mismatch with paired vault"
                        );
                        continue;
                    }
                }
            }
            let Some(sig) = rec
                .key_xpub_signature
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                log_warn!(
                    "SSP relay Flux sync record rejected: missing keyXpubSignature from paired BTC key identity"
                );
                continue;
            };
            let Ok(k_id_pub) = k_btc.derive_child(10).and_then(|c| c.derive_child(0)) else {
                continue;
            };
            if verify_btc_message(&rec.key_xpub, sig, &k_id_pub.pubkey).is_err() {
                log_warn!("SSP relay Flux sync record rejected: invalid keyXpubSignature");
                continue;
            }
            let Ok(w_flux) = ExtendedPubKey::from_base58(&vault.wallet_flux_xpub) else {
                continue;
            };
            let Ok(expected_addr0) =
                derive_ssp_flux_address(&w_flux, &rec_flux_xpub, 0, 0, network)
            else {
                log_warn!(
                    "SSP relay Flux sync record rejected: failed to derive Flux 2-of-2 address #0"
                );
                continue;
            };
            if let Some(wx) = rec
                .wallet_xpub
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if wx != vault.wallet_flux_xpub {
                    log_warn!(
                        "SSP relay Flux sync record rejected: walletXpub mismatch with local Flux vault xpub"
                    );
                    continue;
                }
            }
            if let Some(gen_addr) = rec
                .generated_address
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if gen_addr != expected_addr0.address {
                    log_warn!(
                        "SSP relay Flux sync record rejected: generatedAddress mismatch with locally derived Flux 2-of-2 address #0"
                    );
                    continue;
                }
            }
            if let Some(rs_hex) = rec
                .redeem_script
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let expected_rs_hex = hex_encode(&expected_addr0.redeem_script);
                if !rs_hex.eq_ignore_ascii_case(&expected_rs_hex) {
                    log_warn!(
                        "SSP relay Flux sync record rejected: redeemScript mismatch with locally derived Flux 2-of-2 script"
                    );
                    continue;
                }
            }
            if let Ok(addr0) = vault.pair_flux_key_xpub_tofu(&rec.key_xpub, network) {
                log_info!(
                    "SSP Flux cosigner paired via relay (TOFU): verify Flux 2-of-2 address #0 ({}) matches SSP Key before receiving or spending funds",
                    addr0.address
                );
                out.paired_flux_address_0 = Some(addr0.address);
                out.changed = true;
            }
        }
    }

    out.paired_btc_now = !had_btc && vault.is_paired_identity();
    out.paired_flux_now = !had_flux_key && vault.key_flux_xpub.is_some();
    out.awaiting_wk_confirmation = vault.is_paired_identity() && !vault.wk_identity_confirmed;
    out.awaiting_flux_confirmation = vault.is_awaiting_flux_confirmation();
    if out.paired_btc_now {
        out.paired_wk_identity = vault.wk_identity.clone();
    }
    if out.paired_flux_address_0.is_none() && out.awaiting_flux_confirmation {
        out.paired_flux_address_0 = vault
            .pending_flux_address_0(network)
            .ok()
            .flatten()
            .map(|a| a.address);
    }

    if auto_request_flux
        && vault.wk_identity_confirmed
        && vault.key_flux_xpub.is_none()
        && client.request_flux_chain_sync(vault, network).is_ok()
    {
        out.requested_flux_one_tap = true;
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Built-In Pure-Rust Self-Hosted SSP Relay Server (Zero Node.js / Zero MongoDB)
// ---------------------------------------------------------------------------

fn normalize_peer_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            if v6.is_loopback() {
                return IpAddr::V6(v6);
            }
            // Group remote IPv6 clients by /64 prefix so a single /64 allocation cannot
            // bypass per-IP quotas and exhaust the global nonce/entry caches.
            let segs = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(
                segs[0], segs[1], segs[2], segs[3], 0, 0, 0, 0,
            ))
        }
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

fn sync_cap_for_ip(ip: IpAddr) -> usize {
    if ip.is_loopback() {
        MAX_SYNC_ENTRIES_LOOPBACK
    } else {
        MAX_SYNC_ENTRIES_PER_IP
    }
}

fn action_cap_for_ip(ip: IpAddr) -> usize {
    if ip.is_loopback() {
        MAX_ACTION_ENTRIES_LOOPBACK
    } else {
        MAX_ACTION_ENTRIES_PER_IP
    }
}

fn nonce_cap_for_ip(ip: IpAddr) -> usize {
    if ip.is_loopback() {
        MAX_NONCES_LOOPBACK
    } else {
        MAX_NONCES_PER_IP
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum NonceError {
    Replay,
    PerIpLimit,
    GlobalCapacity,
}

fn nonce_error_response(err: NonceError) -> (u16, &'static str, Value) {
    match err {
        NonceError::Replay => (
            401,
            "Unauthorized",
            json!({ "status": "error", "message": "auth nonce replay detected" }),
        ),
        NonceError::PerIpLimit => (
            429,
            "Too Many Requests",
            json!({ "status": "error", "message": "per-IP relay nonce rate limit reached" }),
        ),
        NonceError::GlobalCapacity => (
            503,
            "Service Unavailable",
            json!({ "status": "error", "message": "relay nonce capacity reached" }),
        ),
    }
}

fn byte_cap_for_ip(ip: IpAddr) -> usize {
    if ip.is_loopback() {
        MAX_RELAY_STORED_BYTES_LOOPBACK
    } else {
        MAX_RELAY_STORED_BYTES_PER_IP
    }
}

fn conn_cap_for_ip(ip: IpAddr) -> usize {
    if ip.is_loopback() {
        MAX_RELAY_CONNS_LOOPBACK
    } else {
        MAX_RELAY_CONNS_PER_IP
    }
}

fn validate_sync_record_bounds(rec: &SspSyncRecord) -> Result<(), &'static str> {
    if rec.chain.trim().is_empty() || rec.chain.len() > MAX_RELAY_CHAIN_LEN {
        return Err("sync chain field invalid or too long");
    }
    if rec.wallet_identity.trim().is_empty() || rec.wallet_identity.len() > MAX_RELAY_IDENTITY_LEN {
        return Err("sync walletIdentity field invalid or too long");
    }
    if rec.key_xpub.trim().is_empty() || rec.key_xpub.len() > MAX_RELAY_XPUB_LEN {
        return Err("sync keyXpub field invalid or too long");
    }
    if rec.wk_identity.trim().is_empty() || rec.wk_identity.len() > MAX_RELAY_IDENTITY_LEN {
        return Err("sync wkIdentity field invalid or too long");
    }
    if rec
        .generated_address
        .as_ref()
        .is_some_and(|s| s.len() > MAX_RELAY_IDENTITY_LEN)
    {
        return Err("sync generatedAddress field too long");
    }
    if rec
        .wallet_xpub
        .as_ref()
        .is_some_and(|s| s.len() > MAX_RELAY_XPUB_LEN)
    {
        return Err("sync walletXpub field too long");
    }
    if rec
        .redeem_script
        .as_ref()
        .is_some_and(|s| s.len() > MAX_RELAY_SCRIPT_HEX_LEN)
    {
        return Err("sync redeemScript field too long");
    }
    if rec
        .witness_script
        .as_ref()
        .is_some_and(|s| s.len() > MAX_RELAY_SCRIPT_HEX_LEN)
    {
        return Err("sync witnessScript field too long");
    }
    if rec
        .key_xpub_signature
        .as_ref()
        .is_some_and(|s| s.len() > MAX_RELAY_SIG_LEN)
    {
        return Err("sync keyXpubSignature field too long");
    }
    Ok(())
}

fn validate_action_record_bounds(rec: &SspActionRecord) -> Result<(), &'static str> {
    if rec.chain.trim().is_empty() || rec.chain.len() > MAX_RELAY_CHAIN_LEN {
        return Err("action chain field invalid or too long");
    }
    if rec.path.len() > MAX_RELAY_PATH_LEN {
        return Err("action path field too long");
    }
    if rec.wk_identity.trim().is_empty() || rec.wk_identity.len() > MAX_RELAY_IDENTITY_LEN {
        return Err("action wkIdentity field invalid or too long");
    }
    if rec.action.trim().is_empty() || rec.action.len() > MAX_RELAY_ACTION_NAME_LEN {
        return Err("action type field invalid or too long");
    }
    if rec.payload.len() > MAX_RELAY_ACTION_PAYLOAD_LEN {
        return Err("action payload exceeds maximum allowed size");
    }
    if let Some(utxos) = rec.utxos.as_ref() {
        if utxos.len() > MAX_RELAY_ACTION_UTXOS {
            return Err("action utxos list exceeds maximum length");
        }
        for u in utxos {
            if u.txid.len() > 64
                || u.script_pub_key.len() > MAX_RELAY_SCRIPT_HEX_LEN
                || u.satoshis.len() > 32
            {
                return Err("action utxo field exceeds maximum length");
            }
        }
    }
    Ok(())
}

fn approx_sync_record_bytes(rec: &SspSyncRecord) -> usize {
    128usize
        .saturating_add(rec.chain.len())
        .saturating_add(rec.wallet_identity.len())
        .saturating_add(rec.key_xpub.len())
        .saturating_add(rec.wk_identity.len())
        .saturating_add(rec.generated_address.as_ref().map_or(0, String::len))
        .saturating_add(rec.wallet_xpub.as_ref().map_or(0, String::len))
        .saturating_add(rec.redeem_script.as_ref().map_or(0, String::len))
        .saturating_add(rec.witness_script.as_ref().map_or(0, String::len))
        .saturating_add(rec.key_xpub_signature.as_ref().map_or(0, String::len))
}

fn approx_action_record_bytes(rec: &SspActionRecord) -> usize {
    let utxo_bytes: usize = rec.utxos.as_ref().map_or(0, |list| {
        list.iter()
            .map(|u| {
                64usize
                    .saturating_add(u.txid.len())
                    .saturating_add(u.script_pub_key.len())
                    .saturating_add(u.satoshis.len())
            })
            .fold(0usize, usize::saturating_add)
    });
    128usize
        .saturating_add(rec.chain.len())
        .saturating_add(rec.path.len())
        .saturating_add(rec.wk_identity.len())
        .saturating_add(rec.action.len())
        .saturating_add(rec.payload.len())
        .saturating_add(utxo_bytes)
}

struct RelayPerIpConnTracker {
    counts: Mutex<HashMap<IpAddr, usize>>,
}

struct RelayIpConnGuard {
    tracker: Arc<RelayPerIpConnTracker>,
    ip: IpAddr,
}

impl RelayPerIpConnTracker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            counts: Mutex::new(HashMap::new()),
        })
    }

    fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<RelayIpConnGuard> {
        let cap = conn_cap_for_ip(ip);
        let mut guard = self.counts.lock().ok()?;
        let entry = guard.entry(ip).or_insert(0);
        if *entry >= cap {
            return None;
        }
        *entry += 1;
        Some(RelayIpConnGuard {
            tracker: Arc::clone(self),
            ip,
        })
    }
}

impl Drop for RelayIpConnGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.tracker.counts.lock() {
            if let Some(count) = guard.get_mut(&self.ip) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    guard.remove(&self.ip);
                }
            }
        }
    }
}

struct StoredSync {
    records: Vec<SspSyncRecord>,
    wk_identity: String,
    authenticated: bool,
    owner_ip: IpAddr,
    stored_bytes: usize,
    expires_at: Instant,
}

struct StoredAction {
    record: SspActionRecord,
    owner_ip: IpAddr,
    stored_bytes: usize,
    expires_at: Instant,
}

#[derive(Default)]
struct RelayStore {
    syncs: HashMap<String, StoredSync>,
    actions: HashMap<String, StoredAction>,
    seen_nonces: HashMap<String, (u64, IpAddr)>,
    seen_nonces_by_expiry: BTreeSet<(u64, u64, String)>,
    nonces_per_ip: HashMap<IpAddr, usize>,
    bytes_per_ip: HashMap<IpAddr, usize>,
    total_stored_bytes: usize,
    nonce_seq: u64,
}

impl RelayStore {
    fn sub_stored_bytes(&mut self, owner_ip: IpAddr, bytes: usize) {
        self.total_stored_bytes = self.total_stored_bytes.saturating_sub(bytes);
        if let Some(ip_bytes) = self.bytes_per_ip.get_mut(&owner_ip) {
            *ip_bytes = ip_bytes.saturating_sub(bytes);
            if *ip_bytes == 0 {
                self.bytes_per_ip.remove(&owner_ip);
            }
        }
    }

    fn try_adjust_stored_bytes(
        &mut self,
        owner_ip: IpAddr,
        old_bytes: usize,
        new_bytes: usize,
    ) -> Result<(), (u16, &'static str, Value)> {
        let cur_ip = self.bytes_per_ip.get(&owner_ip).copied().unwrap_or(0);
        let next_ip = cur_ip.saturating_sub(old_bytes).saturating_add(new_bytes);
        if next_ip > byte_cap_for_ip(owner_ip) {
            return Err((
                429,
                "Too Many Requests",
                json!({ "status": "error", "message": "per-IP relay byte quota reached" }),
            ));
        }
        let next_total = self
            .total_stored_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        if next_total > MAX_RELAY_STORED_BYTES_GLOBAL {
            return Err((
                503,
                "Service Unavailable",
                json!({ "status": "error", "message": "relay global byte capacity reached" }),
            ));
        }
        self.total_stored_bytes = next_total;
        if next_ip == 0 {
            self.bytes_per_ip.remove(&owner_ip);
        } else {
            self.bytes_per_ip.insert(owner_ip, next_ip);
        }
        Ok(())
    }

    fn sweep_expired_at(&mut self, now_instant: Instant, now_ms: u64) {
        let mut expired_bytes: Vec<(IpAddr, usize)> = Vec::new();
        self.syncs.retain(|_, v| {
            if v.expires_at > now_instant {
                true
            } else {
                expired_bytes.push((v.owner_ip, v.stored_bytes));
                false
            }
        });
        self.actions.retain(|_, v| {
            if v.expires_at > now_instant {
                true
            } else {
                expired_bytes.push((v.owner_ip, v.stored_bytes));
                false
            }
        });
        for (ip, bytes) in expired_bytes {
            self.sub_stored_bytes(ip, bytes);
        }
        while let Some((exp, _, _)) = self.seen_nonces_by_expiry.first() {
            if *exp >= now_ms {
                break;
            }
            if let Some((_, _, key)) = self.seen_nonces_by_expiry.pop_first() {
                if let Some((_, ip)) = self.seen_nonces.remove(&key) {
                    if let Some(count) = self.nonces_per_ip.get_mut(&ip) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            self.nonces_per_ip.remove(&ip);
                        }
                    }
                }
            }
        }
    }

    fn sync_count_for_ip(&self, ip: IpAddr) -> usize {
        self.syncs.values().filter(|v| v.owner_ip == ip).count()
    }

    fn action_count_for_ip(&self, ip: IpAddr) -> usize {
        self.actions.values().filter(|v| v.owner_ip == ip).count()
    }

    fn record_nonce(
        &mut self,
        peer_ip: IpAddr,
        identity: &str,
        nonce: &str,
        signed_timestamp_ms: u64,
    ) -> Result<(), NonceError> {
        self.record_nonce_at(peer_ip, identity, nonce, signed_timestamp_ms, now_millis())
    }

    fn record_nonce_at(
        &mut self,
        peer_ip: IpAddr,
        identity: &str,
        nonce: &str,
        signed_timestamp_ms: u64,
        now_ms: u64,
    ) -> Result<(), NonceError> {
        let peer_ip = normalize_peer_ip(peer_ip);
        self.sweep_expired_at(Instant::now(), now_ms);
        let key = format!("{identity}:{nonce}");
        if self.seen_nonces.contains_key(&key) {
            return Err(NonceError::Replay);
        }
        let ip_count = self.nonces_per_ip.get(&peer_ip).copied().unwrap_or(0);
        if ip_count >= nonce_cap_for_ip(peer_ip) {
            return Err(NonceError::PerIpLimit);
        }
        // Reserve dedicated nonce headroom for loopback so remote IPs filling their quotas
        // cannot lock out local node/TUI requests on the built-in relay.
        let global_cap = if peer_ip.is_loopback() {
            MAX_RELAY_NONCES
        } else {
            MAX_RELAY_NONCES.saturating_sub(LOOPBACK_RESERVED_NONCES)
        };
        if self.seen_nonces.len() >= global_cap {
            return Err(NonceError::GlobalCapacity);
        }
        // Expire nonces at `signed_timestamp_ms + skew` (bounded at `now_ms + 2 * skew`) so a
        // request stamped up to `+skew` in the future remains blocked from replay for its entire
        // timestamp validity window (`ts + skew`), preventing premature nonce eviction.
        let max_expires_at_ms = now_ms.saturating_add(RELAY_TIMESTAMP_SKEW_MS.saturating_mul(2));
        let expires_at_ms = signed_timestamp_ms
            .saturating_add(RELAY_TIMESTAMP_SKEW_MS)
            .min(max_expires_at_ms);
        let seq = self.nonce_seq;
        self.nonce_seq = self.nonce_seq.wrapping_add(1);
        self.seen_nonces
            .insert(key.clone(), (expires_at_ms, peer_ip));
        self.seen_nonces_by_expiry.insert((expires_at_ms, seq, key));
        *self.nonces_per_ip.entry(peer_ip).or_insert(0) += 1;
        Ok(())
    }
}

/// Runs a lightweight, pure-Rust SSP Relay v1 HTTP server on `bind_addr`.
/// Returns the bound `SocketAddr` (supports `:0` ephemeral ports in tests).
pub async fn spawn_ssp_relay_server(
    bind_addr: SocketAddr,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<SocketAddr, String> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("failed to bind SSP relay on {bind_addr}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read SSP relay local addr: {e}"))?;
    let store = Arc::new(Mutex::new(RelayStore::default()));
    let conn_limit = Arc::new(Semaphore::new(MAX_RELAY_CONCURRENT_CONNS));
    let ip_conn_tracker = RelayPerIpConnTracker::new();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                accept = listener.accept() => {
                    match accept {
                        Ok((stream, peer)) => {
                            let peer_ip = normalize_peer_ip(peer.ip());
                            let Some(ip_guard) = ip_conn_tracker.try_acquire(peer_ip) else {
                                drop(stream);
                                continue;
                            };
                            let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                                drop(ip_guard);
                                drop(stream);
                                continue;
                            };
                            let store = Arc::clone(&store);
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _ip_guard = ip_guard;
                                let _ = handle_relay_connection(stream, peer_ip, store).await;
                            });
                        }
                        Err(err) => {
                            log_warn!("SSP relay accept error (retrying): {err}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
    });

    Ok(local_addr)
}

async fn handle_relay_connection(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    store: Arc<Mutex<RelayStore>>,
) -> Result<(), ()> {
    let deadline = tokio::time::Instant::now() + RELAY_REQUEST_DEADLINE;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    let mut header_scan_offset = 0usize;
    let mut content_len = 0usize;

    loop {
        let n = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_RELAY_HTTP_BYTES {
            let _ = send_json_response(
                &mut stream,
                413,
                "Payload Too Large",
                json!({"status": "error", "message": "payload too large"}),
            )
            .await;
            return Ok(());
        }
        if header_end.is_none() {
            if let Some(rel_pos) = buf[header_scan_offset..]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
            {
                let pos = header_scan_offset + rel_pos;
                if pos > MAX_RELAY_REQUEST_HEADERS_BYTES {
                    let _ = send_json_response(
                        &mut stream,
                        431,
                        "Request Header Fields Too Large",
                        json!({"status": "error", "message": "request headers too large"}),
                    )
                    .await;
                    return Ok(());
                }
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&buf[..pos]);
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            let parsed = v.trim().parse::<usize>().unwrap_or(usize::MAX);
                            if parsed > MAX_RELAY_HTTP_BYTES {
                                let _ = send_json_response(
                                    &mut stream,
                                    413,
                                    "Payload Too Large",
                                    json!({"status": "error", "message": "payload too large"}),
                                )
                                .await;
                                return Ok(());
                            }
                            content_len = parsed;
                        }
                    }
                }
            } else {
                header_scan_offset = buf.len().saturating_sub(3);
                if buf.len() > MAX_RELAY_REQUEST_HEADERS_BYTES {
                    let _ = send_json_response(
                        &mut stream,
                        431,
                        "Request Header Fields Too Large",
                        json!({"status": "error", "message": "request headers too large"}),
                    )
                    .await;
                    return Ok(());
                }
            }
        }
        if let Some(end) = header_end {
            let Some(expected_total) = end.checked_add(content_len) else {
                let _ = send_json_response(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    json!({"status": "error", "message": "invalid content-length"}),
                )
                .await;
                return Ok(());
            };
            if expected_total > MAX_RELAY_HTTP_BYTES {
                let _ = send_json_response(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    json!({"status": "error", "message": "payload too large"}),
                )
                .await;
                return Ok(());
            }
            if buf.len() >= expected_total {
                break;
            }
        }
    }

    let Some(end) = header_end else {
        return Ok(());
    };
    let head_str = String::from_utf8_lossy(&buf[..end - 4]);
    let mut lines = head_str.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body_end = end.saturating_add(content_len).min(buf.len());
    let body_bytes = &buf[end..body_end];

    if method == "OPTIONS" {
        let resp =
            "HTTP/1.1 204 No Content\r\nAllow: GET, POST, OPTIONS\r\nConnection: close\r\n\r\n";
        let _ = tokio::time::timeout(RELAY_WRITE_TIMEOUT, stream.write_all(resp.as_bytes())).await;
        return Ok(());
    }

    let (status_code, status_text, body) =
        route_relay_request(peer_ip, method, path, &headers, body_bytes, &store);
    let _ = send_json_response(&mut stream, status_code, status_text, body).await;
    Ok(())
}

async fn send_json_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: Value,
) -> Result<(), ()> {
    let payload = body.to_string();
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    tokio::time::timeout(RELAY_WRITE_TIMEOUT, stream.write_all(resp.as_bytes()))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

fn check_read_headers_required(
    path: &str,
    identity: &str,
    headers: &HashMap<String, String>,
) -> Result<(String, u64), String> {
    let sig = headers
        .get("x-ssp-signature")
        .ok_or_else(|| "missing x-ssp-signature header".to_string())?;
    let msg = headers
        .get("x-ssp-message")
        .ok_or_else(|| "missing x-ssp-message header".to_string())?;
    let pk = headers
        .get("x-ssp-publickey")
        .ok_or_else(|| "missing x-ssp-publickey header".to_string())?;
    let expected_hash = hex_encode(&sha256(format!("GET {path}").as_bytes()));
    let (nonce, signed_ts, _) = verify_auth_fields(
        identity,
        "read",
        Some(&expected_hash),
        sig,
        msg,
        pk,
        headers.get("x-ssp-witnessscript").map(String::as_str),
    )?;
    Ok((nonce, signed_ts))
}

fn strip_json_auth_fields_preserving_order(raw_json: &[u8], strip_witness: bool) -> Option<String> {
    let s = std::str::from_utf8(raw_json).ok()?.trim();
    if !s.starts_with('{') || !s.ends_with('}') {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 1usize;
    let end = bytes.len() - 1;
    let mut kept: Vec<&str> = Vec::new();
    while i < end {
        while i < end && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= end {
            break;
        }
        let entry_start = i;
        if bytes[i] != b'"' {
            return None;
        }
        i += 1;
        let key_start = i;
        while i < end {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                break;
            }
            i += 1;
        }
        if i >= end {
            return None;
        }
        let key = &s[key_start..i];
        i += 1; // closing quote
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= end || bytes[i] != b':' {
            return None;
        }
        i += 1;
        while i < end && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        // Scan JSON value respecting strings and nested braces/brackets.
        let mut depth = 0i32;
        let mut in_str = false;
        while i < end {
            let b = bytes[i];
            if in_str {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'"' => {
                    in_str = true;
                    i += 1;
                }
                b'{' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    i += 1;
                }
                b',' if depth == 0 => break,
                _ => i += 1,
            }
        }
        let entry = s[entry_start..i].trim();
        let is_auth_key = matches!(key, "signature" | "message" | "publicKey")
            || (strip_witness && key == "witnessScript");
        if !is_auth_key {
            kept.push(entry);
        }
    }
    Some(format!("{{{}}}", kept.join(",")))
}

fn check_post_auth_required(
    expected_identity: &str,
    expected_action: &str,
    raw_body: &[u8],
    raw_obj: &serde_json::Map<String, Value>,
) -> Result<(String, u64, Option<[[u8; 33]; 2]>), String> {
    let sig = raw_obj
        .get("signature")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing POST auth signature".to_string())?;
    let msg = raw_obj
        .get("message")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing POST auth message".to_string())?;
    let pk = raw_obj
        .get("publicKey")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing POST auth publicKey".to_string())?;
    let ws = raw_obj.get("witnessScript").and_then(|v| v.as_str());

    // Build candidate body hashes matching both wire-order JS `JSON.stringify`
    // (used by SSP Key mobile app) and canonical sorted-key serde JSON.
    let mut candidate_hashes: Vec<String> = Vec::with_capacity(4);
    if let Some(ordered) = strip_json_auth_fields_preserving_order(raw_body, true) {
        candidate_hashes.push(hex_encode(&sha256(ordered.as_bytes())));
    }
    if let Some(ordered_with_ws) = strip_json_auth_fields_preserving_order(raw_body, false) {
        candidate_hashes.push(hex_encode(&sha256(ordered_with_ws.as_bytes())));
    }
    let mut stripped = raw_obj.clone();
    stripped.remove("signature");
    stripped.remove("message");
    stripped.remove("publicKey");
    candidate_hashes.push(hex_encode(&sha256(
        Value::Object(stripped.clone()).to_string().as_bytes(),
    )));
    stripped.remove("witnessScript");
    candidate_hashes.push(hex_encode(&sha256(
        Value::Object(stripped).to_string().as_bytes(),
    )));

    // First verify signature, identity derivation, timestamp, nonce, and action.
    let (nonce, signed_ts, multisig_pubkeys) =
        verify_auth_fields(expected_identity, expected_action, None, sig, msg, pk, ws)?;

    // Enforce that the signed `data` field is present and matches one of the valid payload hashes.
    let parsed: Value =
        serde_json::from_str(msg).map_err(|e| format!("invalid auth message JSON: {e}"))?;
    let claimed_hash = parsed
        .get("data")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "auth message missing required data hash".to_string())?;
    if !candidate_hashes.iter().any(|h| h == claimed_hash) {
        return Err("auth data hash mismatch".to_string());
    }
    Ok((nonce, signed_ts, multisig_pubkeys))
}

fn route_relay_request(
    peer_ip: IpAddr,
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body_bytes: &[u8],
    store: &Arc<Mutex<RelayStore>>,
) -> (u16, &'static str, Value) {
    let peer_ip = normalize_peer_ip(peer_ip);
    if method == "GET" && (path == "/v1/health" || path == "/health" || path == "/") {
        return (
            200,
            "OK",
            json!({
                "status": "ok",
                "engine": "fluxd-rust-ssp-relay",
                "ttlSeconds": RELAY_RECORD_TTL.as_secs(),
            }),
        );
    }

    if method == "POST" && path == "/v1/token" {
        return (200, "OK", json!({ "status": "success" }));
    }

    if method == "GET" {
        if let Some(id) = path.strip_prefix("/v1/sync/") {
            if id.is_empty() {
                return (
                    400,
                    "Bad Request",
                    json!({ "status": "error", "message": "missing id" }),
                );
            }
            let (nonce, signed_ts) = match check_read_headers_required(path, id, headers) {
                Ok(n) => n,
                Err(err) => {
                    return (
                        401,
                        "Unauthorized",
                        json!({ "status": "error", "message": err }),
                    );
                }
            };
            let Ok(mut guard) = store.lock() else {
                return (500, "Internal Server Error", json!({ "status": "error" }));
            };
            if let Err(err) = guard.record_nonce(peer_ip, id, &nonce, signed_ts) {
                return nonce_error_response(err);
            }
            if let Some(entry) = guard.syncs.get(id) {
                return (
                    200,
                    "OK",
                    json!({ "status": "success", "data": entry.records }),
                );
            }
            return (
                404,
                "Not Found",
                json!({ "status": "error", "message": "no sync record" }),
            );
        }

        if let Some(id) = path.strip_prefix("/v1/action/") {
            if id.is_empty() {
                return (
                    400,
                    "Bad Request",
                    json!({ "status": "error", "message": "missing id" }),
                );
            }
            let (nonce, signed_ts) = match check_read_headers_required(path, id, headers) {
                Ok(n) => n,
                Err(err) => {
                    return (
                        401,
                        "Unauthorized",
                        json!({ "status": "error", "message": err }),
                    );
                }
            };
            let Ok(mut guard) = store.lock() else {
                return (500, "Internal Server Error", json!({ "status": "error" }));
            };
            if let Err(err) = guard.record_nonce(peer_ip, id, &nonce, signed_ts) {
                return nonce_error_response(err);
            }
            if let Some(entry) = guard.actions.get(id) {
                return (
                    200,
                    "OK",
                    json!({ "status": "success", "data": entry.record }),
                );
            }
            return (
                404,
                "Not Found",
                json!({ "status": "error", "message": "no pending action" }),
            );
        }
    }

    if method == "POST" && path == "/v1/sync" {
        let Ok(raw_val) = serde_json::from_slice::<Value>(body_bytes) else {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": "invalid JSON" }),
            );
        };
        let Some(raw_obj) = raw_val.as_object() else {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": "body must be object" }),
            );
        };
        let Ok(record) = serde_json::from_value::<SspSyncRecord>(raw_val.clone()) else {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": "invalid sync payload" }),
            );
        };
        if let Err(msg) = validate_sync_record_bounds(&record) {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": msg }),
            );
        }
        let (nonce, signed_ts, multisig_pubkeys) =
            match check_post_auth_required(&record.wk_identity, "sync", body_bytes, raw_obj) {
                Ok(v) => v,
                Err(err) => {
                    return (
                        401,
                        "Unauthorized",
                        json!({ "status": "error", "message": err }),
                    );
                }
            };
        // Reject any non-P2WSH `wkIdentity` and bind `walletIdentity` to a pubkey inside `witnessScript`.
        let Some(pks) = multisig_pubkeys else {
            return (
                401,
                "Unauthorized",
                json!({
                    "status": "error",
                    "message": "wkIdentity must be a P2WSH multisig identity with valid witnessScript"
                }),
            );
        };
        let matches_wallet_id = btc_p2pkh_address(&pks[0]) == record.wallet_identity
            || btc_p2pkh_address(&pks[1]) == record.wallet_identity;
        if !matches_wallet_id {
            return (
                401,
                "Unauthorized",
                json!({
                    "status": "error",
                    "message": "walletIdentity does not match either key in wkIdentity witnessScript"
                }),
            );
        }

        let Ok(mut guard) = store.lock() else {
            return (500, "Internal Server Error", json!({ "status": "error" }));
        };
        if let Err(err) = guard.record_nonce(peer_ip, &record.wk_identity, &nonce, signed_ts) {
            return nonce_error_response(err);
        }
        let new_rec_bytes = approx_sync_record_bytes(&record);
        let (owner_ip, old_entry_bytes, next_entry_bytes) = if let Some(existing) =
            guard.syncs.get(&record.wallet_identity)
        {
            if existing.wk_identity != record.wk_identity {
                return (
                    409,
                    "Conflict",
                    json!({
                        "status": "error",
                        "message": "live sync record belongs to a different SSP wkIdentity"
                    }),
                );
            }
            let kept_count = existing
                .records
                .iter()
                .filter(|r| r.chain != record.chain)
                .count();
            if kept_count >= MAX_RELAY_SYNC_RECORDS_PER_WALLET {
                return (
                    400,
                    "Bad Request",
                    json!({ "status": "error", "message": "too many sync chains for wallet" }),
                );
            }
            let kept_bytes: usize = existing
                .records
                .iter()
                .filter(|r| r.chain != record.chain)
                .map(approx_sync_record_bytes)
                .fold(0usize, usize::saturating_add);
            (
                existing.owner_ip,
                existing.stored_bytes,
                kept_bytes.saturating_add(new_rec_bytes),
            )
        } else {
            if guard.sync_count_for_ip(peer_ip) >= sync_cap_for_ip(peer_ip) {
                return (
                    429,
                    "Too Many Requests",
                    json!({ "status": "error", "message": "per-IP relay sync capacity reached" }),
                );
            }
            if guard.syncs.len() >= MAX_RELAY_SYNC_ENTRIES {
                return (
                    503,
                    "Service Unavailable",
                    json!({ "status": "error", "message": "relay sync capacity reached" }),
                );
            }
            (peer_ip, 0, new_rec_bytes)
        };
        if let Err(resp) =
            guard.try_adjust_stored_bytes(owner_ip, old_entry_bytes, next_entry_bytes)
        {
            return resp;
        }
        let entry = guard
            .syncs
            .entry(record.wallet_identity.clone())
            .or_insert_with(|| StoredSync {
                records: Vec::new(),
                wk_identity: record.wk_identity.clone(),
                authenticated: true,
                owner_ip,
                stored_bytes: 0,
                expires_at: Instant::now() + RELAY_RECORD_TTL,
            });
        entry.records.retain(|r| r.chain != record.chain);
        entry.records.push(record);
        entry.stored_bytes = next_entry_bytes;
        entry.authenticated = true;
        entry.expires_at = Instant::now() + RELAY_RECORD_TTL;
        return (200, "OK", json!({ "status": "success" }));
    }

    if method == "POST" && path == "/v1/action" {
        let Ok(raw_val) = serde_json::from_slice::<Value>(body_bytes) else {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": "invalid JSON" }),
            );
        };
        let Some(raw_obj) = raw_val.as_object() else {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": "body must be object" }),
            );
        };
        let Ok(record) = serde_json::from_value::<SspActionRecord>(raw_val.clone()) else {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": "invalid action payload" }),
            );
        };
        if let Err(msg) = validate_action_record_bounds(&record) {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": msg }),
            );
        }
        let (nonce, signed_ts, _) =
            match check_post_auth_required(&record.wk_identity, "action", body_bytes, raw_obj) {
                Ok(v) => v,
                Err(err) => {
                    return (
                        401,
                        "Unauthorized",
                        json!({ "status": "error", "message": err }),
                    );
                }
            };

        let Ok(mut guard) = store.lock() else {
            return (500, "Internal Server Error", json!({ "status": "error" }));
        };
        if let Err(err) = guard.record_nonce(peer_ip, &record.wk_identity, &nonce, signed_ts) {
            return nonce_error_response(err);
        }
        let new_bytes = approx_action_record_bytes(&record);
        let (owner_ip, old_bytes) = if let Some(existing) = guard.actions.get(&record.wk_identity) {
            (existing.owner_ip, existing.stored_bytes)
        } else {
            if guard.action_count_for_ip(peer_ip) >= action_cap_for_ip(peer_ip) {
                return (
                    429,
                    "Too Many Requests",
                    json!({ "status": "error", "message": "per-IP relay action capacity reached" }),
                );
            }
            if guard.actions.len() >= MAX_RELAY_ACTION_ENTRIES {
                return (
                    503,
                    "Service Unavailable",
                    json!({ "status": "error", "message": "relay action capacity reached" }),
                );
            }
            (peer_ip, 0)
        };
        if let Err(resp) = guard.try_adjust_stored_bytes(owner_ip, old_bytes, new_bytes) {
            return resp;
        }
        guard.actions.insert(
            record.wk_identity.clone(),
            StoredAction {
                record,
                owner_ip,
                stored_bytes: new_bytes,
                expires_at: Instant::now() + RELAY_RECORD_TTL,
            },
        );
        return (200, "OK", json!({ "status": "success" }));
    }

    (
        404,
        "Not Found",
        json!({ "status": "error", "message": "not found" }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_ssp_relay_roundtrip_sync_action_auth_and_takeover_guard() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let bound = rt
            .block_on(spawn_ssp_relay_server(
                "127.0.0.1:0".parse().unwrap(),
                shutdown_rx,
            ))
            .expect("spawn built-in ssp relay");
        let base_url = format!("http://{bound}");

        let mut wallet = SspVaultState::from_seed(&[0x33; 32], Some(&base_url)).unwrap();
        let phone = SspVaultState::from_seed(&[0x44; 32], Some(&base_url)).unwrap();
        let attacker = SspVaultState::from_seed(&[0x99; 32], Some(&base_url)).unwrap();

        let wk_id = wallet.pair_btc_key_xpub(&phone.wallet_btc_xpub).unwrap();
        let ws_hex = wallet.wk_witness_script_hex.clone();

        let client = SspRelayClient::new(&base_url);
        let (phone_sk, phone_pk) = phone.identity_signing_key().unwrap();

        // 1. Phone posts signed Flux sync record to built-in relay.
        let sync_rec = SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: wallet.wallet_identity.clone(),
            key_xpub: phone.wallet_flux_xpub.clone(),
            wk_identity: wk_id.clone(),
            generated_address: None,
            wallet_xpub: Some(wallet.wallet_flux_xpub.clone()),
            redeem_script: None,
            witness_script: ws_hex.clone(),
            key_xpub_signature: None,
        };
        client
            .post_sync(&sync_rec, &phone_sk, &phone_pk, ws_hex.as_deref())
            .expect("phone posts sync");

        // 2. Attacker with different wkIdentity must be blocked (409 Conflict) from overwriting live sync!
        let (att_sk, att_pk) = attacker.identity_signing_key().unwrap();
        let mut fake_wallet = SspVaultState::from_seed(&[0x33; 32], Some(&base_url)).unwrap();
        let fake_wk = fake_wallet
            .pair_btc_key_xpub(&attacker.wallet_btc_xpub)
            .unwrap();
        let takeover = SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: wallet.wallet_identity.clone(),
            key_xpub: attacker.wallet_flux_xpub.clone(),
            wk_identity: fake_wk,
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: fake_wallet.wk_witness_script_hex.clone(),
            key_xpub_signature: None,
        };
        assert!(
            client
                .post_sync(
                    &takeover,
                    &att_sk,
                    &att_pk,
                    fake_wallet.wk_witness_script_hex.as_deref()
                )
                .is_err(),
            "live sync takeover must be rejected"
        );

        // 3. Wallet polls GET /v1/sync/<walletIdentity> with RA-4 signed headers.
        let records = client.poll_sync(&wallet).expect("wallet polls sync");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].key_xpub, phone.wallet_flux_xpub);

        // 4. Wallet posts Flux partial TX action, then polls it back via RA-4 wkIdentity auth.
        let tx_action = SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: wk_id.clone(),
            action: "tx".to_string(),
            payload: "0400008085202f89deadbeef".to_string(),
            utxos: None,
        };
        client
            .post_action(&wallet, &tx_action)
            .expect("post action");
        let fetched = client
            .poll_action(&wallet)
            .expect("poll action")
            .expect("action present");
        assert_eq!(fetched.payload, "0400008085202f89deadbeef");
        assert_eq!(fetched.chain, "flux");
        assert_eq!(
            classify_tx_action_response(&fetched),
            SspTxActionOutcome::Pending
        );

        // 5. Phone approves transaction (`action: "txid"` -> 64-hex txid), then tests rejection (`txrejected`).
        let txid_hex = "a".repeat(64);
        let approved = SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: wk_id.clone(),
            action: "txid".to_string(),
            payload: txid_hex.clone(),
            utxos: None,
        };
        client
            .post_action(&wallet, &approved)
            .expect("post approved txid");
        let polled_ok = client.poll_action(&wallet).unwrap().unwrap();
        assert_eq!(
            classify_tx_action_response(&polled_ok),
            SspTxActionOutcome::ApprovedTxid(txid_hex)
        );

        let rejected = SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: wk_id.clone(),
            action: "txrejected".to_string(),
            payload: "user cancelled".to_string(),
            utxos: None,
        };
        client
            .post_action(&wallet, &rejected)
            .expect("post txrejected");
        let polled_rej = client.poll_action(&wallet).unwrap().unwrap();
        assert!(matches!(
            classify_tx_action_response(&polled_rej),
            SspTxActionOutcome::Rejected(_)
        ));

        // 6. Test one-tap `chainsyncrequest` triggered automatically when BTC sync arrives first.
        let mut fresh_wallet = SspVaultState::from_seed(&[0x77; 32], Some(&base_url)).unwrap();
        let fresh_phone = SspVaultState::from_seed(&[0x88; 32], Some(&base_url)).unwrap();
        let mut tmp_pair = fresh_wallet.clone();
        let fresh_wk = tmp_pair
            .pair_btc_key_xpub(&fresh_phone.wallet_btc_xpub)
            .unwrap();
        let (f_sk, f_pk) = fresh_phone.identity_signing_key().unwrap();
        let btc_sync = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: fresh_wallet.wallet_identity.clone(),
            key_xpub: fresh_phone.wallet_btc_xpub.clone(),
            wk_identity: fresh_wk,
            generated_address: None,
            wallet_xpub: Some(fresh_wallet.wallet_btc_xpub.clone()),
            redeem_script: None,
            witness_script: tmp_pair.wk_witness_script_hex.clone(),
            key_xpub_signature: None,
        };
        client
            .post_sync(
                &btc_sync,
                &f_sk,
                &f_pk,
                tmp_pair.wk_witness_script_hex.as_deref(),
            )
            .expect("phone posts btc sync");

        let outcome =
            poll_and_apply_ssp_sync(&mut fresh_wallet, Network::Mainnet, true).expect("poll sync");
        assert!(outcome.paired_btc_now);
        assert!(outcome.awaiting_wk_confirmation);
        assert_eq!(outcome.paired_wk_identity, fresh_wallet.wk_identity);
        assert!(!outcome.paired_flux_now);
        assert!(
            !outcome.requested_flux_one_tap,
            "must NOT auto-send Flux chainsyncrequest before operator confirms TOFU wkIdentity"
        );
        // Once the operator confirms the wkIdentity fingerprint, auto_request_flux dispatches.
        fresh_wallet
            .confirm_wk_identity(outcome.paired_wk_identity.as_deref())
            .expect("confirm fingerprint");
        let confirmed_outcome = poll_and_apply_ssp_sync(&mut fresh_wallet, Network::Mainnet, true)
            .expect("poll after confirm");
        assert!(!confirmed_outcome.awaiting_wk_confirmation);
        assert!(
            confirmed_outcome.requested_flux_one_tap,
            "should send one-tap chainsyncrequest for Flux once TOFU wkIdentity is confirmed"
        );
        let chain_req = client
            .poll_action(&fresh_wallet)
            .expect("poll chainsyncrequest")
            .expect("chainsyncrequest posted");
        assert_eq!(chain_req.action, "chainsyncrequest");
        assert_eq!(chain_req.chain, "btc");
        assert!(chain_req.payload.contains("\"chain\":\"flux\""));

        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn ssp_relay_enforces_mandatory_auth_replay_protection_https_and_no_xpub_overwrite() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let bound = rt
            .block_on(spawn_ssp_relay_server(
                "127.0.0.1:0".parse().unwrap(),
                shutdown_rx,
            ))
            .expect("spawn relay");
        let base_url = format!("http://{bound}");

        // 1. Remote plaintext HTTP URLs must be rejected; loopback HTTP and remote HTTPS allowed.
        assert!(validate_relay_url_security("https://relay.sspwallet.io").is_ok());
        assert!(validate_relay_url_security("http://127.0.0.1:3080").is_ok());
        assert!(validate_relay_url_security("http://evil.example.com:3080").is_err());

        // 2. Arbitrary payload in txid action must NOT be classified as ApprovedTxid.
        let bogus_action = SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: "bc1qtest".to_string(),
            action: "txid".to_string(),
            payload: "not-a-valid-txid-or-raw-tx".to_string(),
            utxos: None,
        };
        assert_eq!(
            classify_tx_action_response(&bogus_action),
            SspTxActionOutcome::Pending
        );

        // 3. Unsigned GET and POST to relay must be rejected with 401.
        let unauth_get = minreq::get(format!("{base_url}/v1/sync/1TestIdentity"))
            .with_timeout(5)
            .send()
            .expect("send get");
        assert_eq!(unauth_get.status_code, 401);

        let unauth_post = minreq::post(format!("{base_url}/v1/action"))
            .with_timeout(5)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "chain": "flux",
                    "path": "0-0",
                    "wkIdentity": "bc1qtest",
                    "action": "txid",
                    "payload": "a".repeat(64)
                })
                .to_string(),
            )
            .send()
            .expect("send post");
        assert_eq!(unauth_post.status_code, 401);

        // 4. Replay of a signed GET request must fail on the second attempt (401).
        let wallet = SspVaultState::from_seed(&[0x12; 32], Some(&base_url)).unwrap();
        let path = format!("/v1/sync/{}", wallet.wallet_identity);
        let (sk, pk) = wallet.identity_signing_key().unwrap();
        let headers = build_read_auth_headers(&path, &wallet.wallet_identity, &sk, &pk, None);
        let mut req1 = minreq::get(format!("{base_url}{path}")).with_timeout(5);
        let mut req2 = minreq::get(format!("{base_url}{path}")).with_timeout(5);
        for (k, v) in &headers {
            req1 = req1.with_header(*k, v.as_str());
            req2 = req2.with_header(*k, v.as_str());
        }
        assert_eq!(req1.send().unwrap().status_code, 404);
        assert_eq!(req2.send().unwrap().status_code, 401);

        // 5. Already-paired cosigner xpubs must NEVER be overwritten by relay poll.
        let mut paired_wallet = SspVaultState::from_seed(&[0x22; 32], Some(&base_url)).unwrap();
        let legit_phone = SspVaultState::from_seed(&[0x33; 32], Some(&base_url)).unwrap();
        let attacker_phone = SspVaultState::from_seed(&[0x44; 32], Some(&base_url)).unwrap();
        let wk_id = paired_wallet
            .pair_btc_key_xpub(&legit_phone.wallet_btc_xpub)
            .unwrap();
        paired_wallet
            .pair_flux_key_xpub(&legit_phone.wallet_flux_xpub, Network::Mainnet)
            .unwrap();
        let orig_btc = paired_wallet.key_btc_xpub.clone();
        let orig_flux = paired_wallet.key_flux_xpub.clone();
        let (p_sk, p_pk) = legit_phone.identity_signing_key().unwrap();
        let client = SspRelayClient::new(&base_url);
        let malicious_rec = SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: paired_wallet.wallet_identity.clone(),
            key_xpub: attacker_phone.wallet_flux_xpub.clone(),
            wk_identity: wk_id,
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: paired_wallet.wk_witness_script_hex.clone(),
            key_xpub_signature: None,
        };
        client
            .post_sync(
                &malicious_rec,
                &p_sk,
                &p_pk,
                paired_wallet.wk_witness_script_hex.as_deref(),
            )
            .expect("post sync");
        let outcome =
            poll_and_apply_ssp_sync(&mut paired_wallet, Network::Mainnet, false).expect("poll");
        assert!(!outcome.changed);
        assert_eq!(paired_wallet.key_btc_xpub, orig_btc);
        assert_eq!(paired_wallet.key_flux_xpub, orig_flux);

        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn post_sync_rejects_non_p2wsh_wk_identity_and_requires_signed_flux_xpub_when_btc_paired() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let bound = rt
            .block_on(spawn_ssp_relay_server(
                "127.0.0.1:0".parse().unwrap(),
                shutdown_rx,
            ))
            .expect("spawn relay");
        let base_url = format!("http://{bound}");

        let mut victim_wallet = SspVaultState::from_seed(&[0x51; 32], Some(&base_url)).unwrap();
        let legit_phone = SspVaultState::from_seed(&[0x52; 32], Some(&base_url)).unwrap();
        let attacker = SspVaultState::from_seed(&[0x53; 32], Some(&base_url)).unwrap();
        let attacker_b = SspVaultState::from_seed(&[0x54; 32], Some(&base_url)).unwrap();

        let (att_sk, att_pk) = attacker.identity_signing_key().unwrap();
        let client = SspRelayClient::new(&base_url);

        // 1. Non-P2WSH (P2PKH `1...`) wkIdentity on POST /v1/sync must be rejected with 401
        // even when signed with the attacker's own matching P2PKH key!
        let p2pkh_wk_record = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: victim_wallet.wallet_identity.clone(),
            key_xpub: attacker.wallet_btc_xpub.clone(),
            wk_identity: attacker.wallet_identity.clone(),
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: None,
            key_xpub_signature: None,
        };
        let err = client
            .post_sync(&p2pkh_wk_record, &att_sk, &att_pk, None)
            .expect_err("non-P2WSH wkIdentity must be rejected");
        assert!(err.contains("401"), "expected 401, got: {err}");

        // 2. P2WSH wkIdentity whose witnessScript does NOT include victim's walletIdentity -> 401.
        let mut att_pair = attacker.clone();
        let att_wk = att_pair
            .pair_btc_key_xpub(&attacker_b.wallet_btc_xpub)
            .unwrap();
        let unbound_p2wsh = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: victim_wallet.wallet_identity.clone(),
            key_xpub: attacker.wallet_btc_xpub.clone(),
            wk_identity: att_wk,
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: att_pair.wk_witness_script_hex.clone(),
            key_xpub_signature: None,
        };
        let err = client
            .post_sync(
                &unbound_p2wsh,
                &att_sk,
                &att_pk,
                att_pair.wk_witness_script_hex.as_deref(),
            )
            .expect_err("unbound walletIdentity must be rejected");
        assert!(err.contains("401"), "expected 401, got: {err}");

        // 3. Pair victim wallet BTC identity with legit phone, then post an UNSIGNED Flux record
        // directly to the relay (without keyXpubSignature): poll_and_apply_ssp_sync must reject it!
        let wk_id = victim_wallet
            .pair_btc_key_xpub(&legit_phone.wallet_btc_xpub)
            .unwrap();
        let ws_hex = victim_wallet.wk_witness_script_hex.clone();
        let (phone_sk, phone_pk) = legit_phone.identity_signing_key().unwrap();

        let unsigned_flux = SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: victim_wallet.wallet_identity.clone(),
            key_xpub: attacker.wallet_flux_xpub.clone(),
            wk_identity: wk_id.clone(),
            generated_address: None,
            wallet_xpub: Some(victim_wallet.wallet_flux_xpub.clone()),
            redeem_script: None,
            witness_script: ws_hex.clone(),
            key_xpub_signature: None,
        };
        let signed_body = build_signed_post_body(
            "sync",
            &wk_id,
            serde_json::to_value(&unsigned_flux).unwrap(),
            &phone_sk,
            &phone_pk,
            ws_hex.as_deref(),
        )
        .unwrap();
        let resp = minreq::post(format!("{base_url}/v1/sync"))
            .with_timeout(5)
            .with_follow_redirects(false)
            .with_max_redirects(0)
            .with_header("content-type", "application/json")
            .with_body(signed_body.to_string())
            .send()
            .unwrap();
        assert_eq!(resp.status_code, 200);

        let outcome =
            poll_and_apply_ssp_sync(&mut victim_wallet, Network::Mainnet, false).expect("poll");
        assert!(!outcome.changed);
        assert!(!victim_wallet.is_paired_flux());

        // 4. Flux sync record with wrong-key `key_xpub_signature` must also be rejected.
        let wrong_sig_flux = SspSyncRecord {
            key_xpub_signature: Some(sign_btc_message(&attacker.wallet_flux_xpub, &att_sk)),
            ..unsigned_flux.clone()
        };
        client
            .post_sync(&wrong_sig_flux, &phone_sk, &phone_pk, ws_hex.as_deref())
            .expect("post wrong-sig flux");
        let outcome =
            poll_and_apply_ssp_sync(&mut victim_wallet, Network::Mainnet, false).expect("poll");
        assert!(!outcome.changed);
        assert!(!victim_wallet.is_paired_flux());

        // 5. Legitimate Flux sync signed by the paired phone's BTC identity key pairs in TOFU
        //    awaiting explicit Flux address #0 confirmation (M16).
        let expected_flux_addr0 = derive_ssp_flux_address(
            &ExtendedPubKey::from_base58(&victim_wallet.wallet_flux_xpub).unwrap(),
            &ExtendedPubKey::from_base58(&legit_phone.wallet_flux_xpub).unwrap(),
            0,
            0,
            Network::Mainnet,
        )
        .unwrap();

        // 5a. Mismatched generatedAddress or redeemScript MUST be rejected!
        let bad_gen_addr_flux = SspSyncRecord {
            key_xpub: legit_phone.wallet_flux_xpub.clone(),
            generated_address: Some("t3WrongAddress00000000000000000000000".to_string()),
            key_xpub_signature: Some(sign_btc_message(&legit_phone.wallet_flux_xpub, &phone_sk)),
            ..unsigned_flux.clone()
        };
        client
            .post_sync(&bad_gen_addr_flux, &phone_sk, &phone_pk, ws_hex.as_deref())
            .expect("post mismatched generatedAddress flux");
        let outcome =
            poll_and_apply_ssp_sync(&mut victim_wallet, Network::Mainnet, false).expect("poll");
        assert!(!outcome.changed);
        assert!(victim_wallet.key_flux_xpub.is_none());

        let bad_redeem_flux = SspSyncRecord {
            key_xpub: legit_phone.wallet_flux_xpub.clone(),
            generated_address: Some(expected_flux_addr0.address.clone()),
            redeem_script: Some("deadbeef".to_string()),
            key_xpub_signature: Some(sign_btc_message(&legit_phone.wallet_flux_xpub, &phone_sk)),
            ..unsigned_flux.clone()
        };
        client
            .post_sync(&bad_redeem_flux, &phone_sk, &phone_pk, ws_hex.as_deref())
            .expect("post mismatched redeemScript flux");
        let outcome =
            poll_and_apply_ssp_sync(&mut victim_wallet, Network::Mainnet, false).expect("poll");
        assert!(!outcome.changed);
        assert!(victim_wallet.key_flux_xpub.is_none());

        let valid_flux = SspSyncRecord {
            key_xpub: legit_phone.wallet_flux_xpub.clone(),
            generated_address: Some(expected_flux_addr0.address.clone()),
            redeem_script: Some(hex_encode(&expected_flux_addr0.redeem_script)),
            key_xpub_signature: Some(sign_btc_message(&legit_phone.wallet_flux_xpub, &phone_sk)),
            ..unsigned_flux
        };
        client
            .post_sync(&valid_flux, &phone_sk, &phone_pk, ws_hex.as_deref())
            .expect("post valid flux");
        let outcome =
            poll_and_apply_ssp_sync(&mut victim_wallet, Network::Mainnet, false).expect("poll");
        assert!(outcome.changed);
        assert!(outcome.paired_flux_now);
        assert!(outcome.awaiting_flux_confirmation);
        assert_eq!(
            outcome.paired_flux_address_0.as_deref(),
            Some(expected_flux_addr0.address.as_str())
        );
        assert!(
            !victim_wallet.is_paired_flux(),
            "Flux pairing must await explicit Flux address #0 confirmation"
        );
        assert!(victim_wallet
            .derive_flux_receive_addresses(Network::Mainnet)
            .unwrap()
            .is_empty());
        assert_eq!(
            victim_wallet.key_flux_xpub.as_deref(),
            Some(legit_phone.wallet_flux_xpub.as_str())
        );
        // Confirming with the wrong address fails; confirming with the matching address #0 activates.
        assert!(victim_wallet
            .confirm_flux_address(Some("t3Mismatch"), Network::Mainnet)
            .is_err());
        victim_wallet
            .confirm_flux_address(Some(&expected_flux_addr0.address), Network::Mainnet)
            .expect("confirm flux address #0");
        assert!(victim_wallet.is_paired_flux());
        assert_eq!(
            victim_wallet
                .derive_flux_receive_addresses(Network::Mainnet)
                .unwrap()[0]
                .address,
            expected_flux_addr0.address
        );

        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn relay_nonce_cache_clamps_future_timestamps_and_rejects_at_capacity_without_eviction() {
        use std::net::Ipv4Addr;

        let mut store = RelayStore::default();
        let base_now_ms: u64 = 1_750_000_000_000;
        let victim_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
        let attacker_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 20));

        // 1. Future-dated signed timestamp expires at `signed_timestamp_ms + RELAY_TIMESTAMP_SKEW_MS`
        // (C-L6), NOT prematurely at `now_ms + RELAY_TIMESTAMP_SKEW_MS`, so a request stamped +9m
        // in the future cannot be replayed at `now_ms + 10m + 1ms` while still inside its skew window.
        let future_signed_ts = base_now_ms + 9 * 60 * 1000;
        store
            .record_nonce_at(
                attacker_ip,
                "id1",
                "future-nonce",
                future_signed_ts,
                base_now_ms,
            )
            .expect("initial accept");
        let expected_expiry = future_signed_ts + RELAY_TIMESTAMP_SKEW_MS;
        assert_eq!(
            store
                .seen_nonces
                .get("id1:future-nonce")
                .map(|(exp, _)| *exp),
            Some(expected_expiry),
            "future timestamp expiry must cover signed_timestamp_ms + RELAY_TIMESTAMP_SKEW_MS"
        );

        // Replay at `base_now_ms + RELAY_TIMESTAMP_SKEW_MS + 1` (still valid under ts + skew!)
        // MUST still be rejected as Replay.
        assert_eq!(
            store.record_nonce_at(
                attacker_ip,
                "id1",
                "future-nonce",
                future_signed_ts,
                base_now_ms + RELAY_TIMESTAMP_SKEW_MS + 1,
            ),
            Err(NonceError::Replay)
        );
        // Replay is blocked up through the exact `ts + skew` boundary.
        assert_eq!(
            store.record_nonce_at(
                attacker_ip,
                "id1",
                "future-nonce",
                future_signed_ts,
                expected_expiry,
            ),
            Err(NonceError::Replay)
        );
        // Immediately past `ts + RELAY_TIMESTAMP_SKEW_MS`, the nonce expires and is purged.
        store
            .record_nonce_at(
                attacker_ip,
                "id1",
                "future-nonce",
                expected_expiry + 1,
                expected_expiry + 1,
            )
            .expect("nonce swept after full ts + skew window");

        // 2. Per-IP nonce cap rejects floods from one remote IP without evicting existing nonces.
        let mut ip_store = RelayStore::default();
        ip_store
            .record_nonce_at(victim_ip, "victim", "live-nonce", base_now_ms, base_now_ms)
            .expect("victim nonce recorded");
        for i in 0..MAX_NONCES_PER_IP {
            ip_store
                .record_nonce_at(
                    attacker_ip,
                    "attacker",
                    &format!("flood-{i}"),
                    base_now_ms + 9 * 60 * 1000,
                    base_now_ms,
                )
                .expect("within per-IP cap");
        }
        assert_eq!(
            ip_store.record_nonce_at(
                attacker_ip,
                "attacker",
                "flood-over-cap",
                base_now_ms + 9 * 60 * 1000,
                base_now_ms,
            ),
            Err(NonceError::PerIpLimit),
            "per-IP nonce cap must reject attacker flood"
        );
        assert!(
            ip_store.seen_nonces.contains_key("victim:live-nonce"),
            "victim nonce must never be evicted by per-IP flood"
        );

        // 3. Global capacity: fill remote budget (MAX_RELAY_NONCES - LOOPBACK_RESERVED_NONCES)
        // across distinct IPs with a live victim nonce stored first, then verify new remote nonces
        // are REJECTED (no victim eviction!) while loopback still succeeds in its reserved headroom.
        let remote_global_cap = MAX_RELAY_NONCES - LOOPBACK_RESERVED_NONCES;
        let mut load_store = RelayStore::default();
        let t0 = base_now_ms;
        load_store
            .record_nonce_at(victim_ip, "victim", "protected-nonce", t0, t0)
            .expect("record victim nonce");
        for i in 1..remote_global_cap {
            let ip = IpAddr::V4(Ipv4Addr::new(
                10,
                ((i / 65536) % 256) as u8,
                ((i / 256) % 256) as u8,
                (i % 256) as u8,
            ));
            load_store
                .record_nonce_at(ip, "user", &format!("n{i}"), t0 + 9 * 60 * 1000, t0)
                .expect("fill remote global cache");
        }
        assert_eq!(load_store.seen_nonces.len(), remote_global_cap);
        assert_eq!(load_store.seen_nonces_by_expiry.len(), remote_global_cap);

        let extra_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99));
        assert_eq!(
            load_store.record_nonce_at(extra_ip, "extra", "fresh-over-cap", t0, t0),
            Err(NonceError::GlobalCapacity),
            "at remote global capacity, new remote nonces must be rejected rather than evicting live nonces"
        );
        // Loopback retains reserved headroom even when remote capacity is saturated.
        let loopback_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        load_store
            .record_nonce_at(loopback_ip, "local", "reserved-slot", t0, t0)
            .expect("loopback must succeed within reserved nonce headroom");
        assert_eq!(load_store.seen_nonces.len(), remote_global_cap + 1);
        assert!(
            load_store
                .seen_nonces
                .contains_key("victim:protected-nonce"),
            "unexpired victim nonce must remain cached when at capacity"
        );
        assert_eq!(
            load_store.record_nonce_at(victim_ip, "victim", "protected-nonce", t0, t0),
            Err(NonceError::Replay),
            "replaying live victim nonce must still fail with Replay at capacity"
        );

        // Once the full window (`t0 + 9m + skew`) expires, expired entries are pruned and new requests succeed again.
        let after_expiry = t0 + 9 * 60 * 1000 + RELAY_TIMESTAMP_SKEW_MS + 1;
        load_store
            .record_nonce_at(
                extra_ip,
                "extra",
                "fresh-after-expiry",
                after_expiry,
                after_expiry,
            )
            .expect("accepts again once expired nonces are pruned");
        assert_eq!(load_store.seen_nonces.len(), 1);
    }

    #[test]
    fn poll_sync_blocks_pre_btc_unsigned_flux_and_mismatched_btc_commitments() {
        let rt = tokio::runtime::Runtime::new().unwrap();

        let serve_records_once = |records: Vec<SspSyncRecord>| -> String {
            let body = json!({ "status": "success", "data": records }).to_string();
            let addr = rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                tokio::spawn(async move {
                    if let Ok((mut s, _)) = listener.accept().await {
                        let mut buf = [0u8; 4096];
                        let _ = s.read(&mut buf).await;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = s.write_all(resp.as_bytes()).await;
                    }
                });
                addr
            });
            format!("http://{addr}")
        };

        let phone = SspVaultState::from_seed(&[0x71; 32], None).unwrap();
        let attacker = SspVaultState::from_seed(&[0x72; 32], None).unwrap();
        let mut wallet = SspVaultState::from_seed(&[0x70; 32], None).unwrap();

        let mut expected_pair = wallet.clone();
        let expected_wk = expected_pair
            .pair_btc_key_xpub(&phone.wallet_btc_xpub)
            .unwrap();
        let expected_ws = expected_pair.wk_witness_script_hex.clone().unwrap();

        // 1. Pre-BTC unsigned Flux sync record MUST be skipped (H4 inverted else-if fix).
        let unsigned_pre_btc_flux = SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: wallet.wallet_identity.clone(),
            key_xpub: attacker.wallet_flux_xpub.clone(),
            wk_identity: expected_wk.clone(),
            generated_address: None,
            wallet_xpub: Some(wallet.wallet_flux_xpub.clone()),
            redeem_script: None,
            witness_script: Some(expected_ws.clone()),
            key_xpub_signature: None,
        };
        wallet.relay_url = serve_records_once(vec![unsigned_pre_btc_flux]);
        let outcome =
            poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, false).expect("poll pre-btc");
        assert!(!outcome.changed);
        assert!(!outcome.paired_flux_now);
        assert!(!wallet.is_paired_flux());
        assert!(!wallet.is_paired_identity());

        // 2. Pass 1 BTC sync with wrong walletIdentity MUST be rejected.
        let wrong_wallet_id_btc = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: attacker.wallet_identity.clone(),
            key_xpub: phone.wallet_btc_xpub.clone(),
            wk_identity: expected_wk.clone(),
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: Some(expected_ws.clone()),
            key_xpub_signature: None,
        };
        wallet.relay_url = serve_records_once(vec![wrong_wallet_id_btc]);
        let outcome = poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, false)
            .expect("poll wrong walletIdentity");
        assert!(!outcome.changed);
        assert!(!wallet.is_paired_identity());

        // 3. Pass 1 BTC sync with wrong wkIdentity MUST be rejected.
        let wrong_wk_btc = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: wallet.wallet_identity.clone(),
            key_xpub: phone.wallet_btc_xpub.clone(),
            wk_identity: "bc1qwrongwkidentity000000000000000000000000000000000000000000"
                .to_string(),
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: Some(expected_ws.clone()),
            key_xpub_signature: None,
        };
        wallet.relay_url = serve_records_once(vec![wrong_wk_btc]);
        let outcome =
            poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, false).expect("poll wrong wk");
        assert!(!outcome.changed);
        assert!(!wallet.is_paired_identity());

        // 4. Pass 1 BTC sync with wrong witnessScript MUST be rejected.
        let wrong_ws_btc = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: wallet.wallet_identity.clone(),
            key_xpub: phone.wallet_btc_xpub.clone(),
            wk_identity: expected_wk.clone(),
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: Some("deadbeef".to_string()),
            key_xpub_signature: None,
        };
        wallet.relay_url = serve_records_once(vec![wrong_ws_btc]);
        let outcome =
            poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, false).expect("poll wrong ws");
        assert!(!outcome.changed);
        assert!(!wallet.is_paired_identity());

        // 5. Valid Pass 1 BTC sync succeeds and returns paired_wk_identity fingerprint for TOFU check.
        let valid_btc = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: wallet.wallet_identity.clone(),
            key_xpub: phone.wallet_btc_xpub.clone(),
            wk_identity: expected_wk.clone(),
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: Some(expected_ws.clone()),
            key_xpub_signature: None,
        };
        wallet.relay_url = serve_records_once(vec![valid_btc]);
        let outcome =
            poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, false).expect("poll valid btc");
        assert!(outcome.changed);
        assert!(outcome.paired_btc_now);
        assert!(outcome.awaiting_wk_confirmation);
        assert_eq!(
            outcome.paired_wk_identity.as_deref(),
            Some(expected_wk.as_str())
        );

        // 5b. Pass 2 Flux sync MUST wait until operator confirms TOFU wkIdentity fingerprint.
        let (phone_sk, _) = phone.identity_signing_key().unwrap();
        let valid_flux = SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: wallet.wallet_identity.clone(),
            key_xpub: phone.wallet_flux_xpub.clone(),
            wk_identity: expected_wk.clone(),
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: Some(expected_ws.clone()),
            key_xpub_signature: Some(sign_btc_message(&phone.wallet_flux_xpub, &phone_sk)),
        };
        wallet.relay_url = serve_records_once(vec![valid_flux.clone()]);
        let blocked = poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, true)
            .expect("poll unconfirmed flux");
        assert!(!blocked.changed);
        assert!(!wallet.is_paired_flux());
        assert!(!blocked.requested_flux_one_tap);

        // Confirm the TOFU fingerprint.
        wallet
            .confirm_wk_identity(Some(&expected_wk))
            .expect("confirm wkIdentity");

        // 5c. Pass 2 MUST reject cross-chain BTC xpub replay — including SLIP-132 `Zpub`
        //     version-prefix re-encodings of the paired BTC key material!
        let mut raw_btc_xpub = crate::ssp::base58check_decode(&phone.wallet_btc_xpub).unwrap();
        raw_btc_xpub[0..4].copy_from_slice(&[0x02, 0xaa, 0x7e, 0xd3]); // SLIP-132 Zpub
        let zpub_btc = crate::ssp::base58check_encode(&raw_btc_xpub);
        assert_ne!(zpub_btc, phone.wallet_btc_xpub);
        for replayed_xpub in [phone.wallet_btc_xpub.clone(), zpub_btc] {
            let replayed_btc_as_flux = SspSyncRecord {
                chain: "flux".to_string(),
                wallet_identity: wallet.wallet_identity.clone(),
                key_xpub: replayed_xpub.clone(),
                wk_identity: expected_wk.clone(),
                generated_address: None,
                wallet_xpub: None,
                redeem_script: None,
                witness_script: Some(expected_ws.clone()),
                key_xpub_signature: Some(sign_btc_message(&replayed_xpub, &phone_sk)),
            };
            wallet.relay_url = serve_records_once(vec![replayed_btc_as_flux]);
            let replayed = poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, false)
                .expect("poll replayed btc xpub as flux");
            assert!(!replayed.changed);
            assert!(!wallet.is_paired_flux());
        }

        // 6. Pass 2 Flux sync with mismatched walletIdentity MUST be rejected even with valid signature.
        let wrong_wallet_id_flux = SspSyncRecord {
            chain: "flux".to_string(),
            wallet_identity: attacker.wallet_identity.clone(),
            key_xpub: phone.wallet_flux_xpub.clone(),
            wk_identity: expected_wk,
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: Some(expected_ws),
            key_xpub_signature: Some(sign_btc_message(&phone.wallet_flux_xpub, &phone_sk)),
        };
        wallet.relay_url = serve_records_once(vec![wrong_wallet_id_flux]);
        let outcome = poll_and_apply_ssp_sync(&mut wallet, Network::Mainnet, false)
            .expect("poll wrong walletIdentity flux");
        assert!(!outcome.changed);
        assert!(!wallet.is_paired_flux());

        // 7. IPv6 /64 prefix bucketing groups addresses in the same /64 and error body formatter
        //    strips control/BiDi characters and truncates oversized bodies.
        let v6_a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let v6_b: IpAddr = "2001:db8:1:2::ffff".parse().unwrap();
        let v6_c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(normalize_peer_ip(v6_a), normalize_peer_ip(v6_b));
        assert_ne!(normalize_peer_ip(v6_a), normalize_peer_ip(v6_c));
        let huge_dirty = format!("\x1b[31m\u{202E}{}", "x".repeat(512));
        let cleaned = format_relay_error_body(huge_dirty.as_bytes());
        assert!(!cleaned.contains('\x1b'));
        assert!(!cleaned.contains('\u{202E}'));
        assert!(cleaned.ends_with("..."));
        assert!(cleaned.len() <= MAX_RELAY_ERROR_BODY_CHARS + 3);
    }

    #[test]
    fn validate_relay_url_security_rejects_userinfo_bracket_and_control_bypasses() {
        for allowed in [
            "https://relay.sspwallet.io",
            "https://relay.sspwallet.io:443/v1",
            "http://127.0.0.1:3080",
            "http://localhost:3080/v1",
            "http://[::1]:3080",
        ] {
            assert!(
                validate_relay_url_security(allowed).is_ok(),
                "expected URL to be accepted: {allowed}"
            );
        }

        for rejected in [
            "https://[::1]:3080",
            "http://::1",
            "http://127.0.0.1:80@remote.example/v1",
            "http://[::1]@remote.example/v1",
            "http://localhost@remote.example/v1",
            "https://127.0.0.1@relay.sspwallet.io/v1",
            "http://[::1]remote.example/v1",
            "http://127.0.0.1:abc/v1",
            "http://127.0.0.1 /v1",
            "http://127.0.0.1\r\nHost: evil.example/v1",
            "https://relay.sspwallet.io\t/v1",
            "http://127.0.0.1\\@remote.example/v1",
            "http://remote.example/v1",
            "https://",
            "",
        ] {
            assert!(
                validate_relay_url_security(rejected).is_err(),
                "expected URL to be rejected: {rejected:?}"
            );
        }
    }

    #[test]
    fn relay_client_rejects_oversized_streaming_response() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                if let Ok((mut s, _)) = listener.accept().await {
                    let mut req_buf = [0u8; 4096];
                    let _ = s.read(&mut req_buf).await;
                    // Stream > 256 KiB without a Content-Length header.
                    let head = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n";
                    if s.write_all(head).await.is_ok() {
                        let chunk = vec![b'A'; 16 * 1024];
                        let chunks_to_send = (MAX_RELAY_RESPONSE_BYTES / chunk.len()) + 2;
                        for _ in 0..chunks_to_send {
                            if s.write_all(&chunk).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            addr
        });

        let base_url = format!("http://{addr}");
        let wallet = SspVaultState::from_seed(&[0x65; 32], Some(&base_url)).unwrap();
        let client = SspRelayClient::new(&base_url);
        let err = client
            .poll_sync(&wallet)
            .expect_err("oversized streaming relay response must be rejected");
        assert!(
            err.contains("exceeded maximum size"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn relay_store_enforces_per_ip_sync_and_action_caps() {
        use std::net::Ipv4Addr;

        let store = Arc::new(Mutex::new(RelayStore::default()));
        let attacker_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7));
        let other_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 8));
        let headers = HashMap::new();

        let make_pair = |seed_byte: u8| {
            let mut w = SspVaultState::from_seed(&[seed_byte; 32], None).unwrap();
            let p = SspVaultState::from_seed(&[seed_byte.wrapping_add(100); 32], None).unwrap();
            let wk = w.pair_btc_key_xpub(&p.wallet_btc_xpub).unwrap();
            let ws = w.wk_witness_script_hex.clone();
            let (sk, pk) = p.identity_signing_key().unwrap();
            (w, p, wk, ws, sk, pk)
        };

        // 1. Per-IP sync entry cap for remote IP (32).
        for i in 0..MAX_SYNC_ENTRIES_PER_IP {
            let (w, p, wk, ws, sk, pk) = make_pair((i as u8) + 1);
            let rec = SspSyncRecord {
                chain: "btc".to_string(),
                wallet_identity: w.wallet_identity.clone(),
                key_xpub: p.wallet_btc_xpub.clone(),
                wk_identity: wk.clone(),
                generated_address: None,
                wallet_xpub: None,
                redeem_script: None,
                witness_script: ws.clone(),
                key_xpub_signature: Some(sign_btc_message(&p.wallet_btc_xpub, &sk)),
            };
            let body = build_signed_post_body(
                "sync",
                &wk,
                serde_json::to_value(&rec).unwrap(),
                &sk,
                &pk,
                ws.as_deref(),
            )
            .unwrap()
            .to_string();
            let (code, _, _) = route_relay_request(
                attacker_ip,
                "POST",
                "/v1/sync",
                &headers,
                body.as_bytes(),
                &store,
            );
            assert_eq!(code, 200, "entry {i} should succeed");
        }

        let (w_extra, p_extra, wk_extra, ws_extra, sk_extra, pk_extra) = make_pair(200);
        let rec_extra = SspSyncRecord {
            chain: "btc".to_string(),
            wallet_identity: w_extra.wallet_identity.clone(),
            key_xpub: p_extra.wallet_btc_xpub.clone(),
            wk_identity: wk_extra.clone(),
            generated_address: None,
            wallet_xpub: None,
            redeem_script: None,
            witness_script: ws_extra.clone(),
            key_xpub_signature: Some(sign_btc_message(&p_extra.wallet_btc_xpub, &sk_extra)),
        };
        let body_extra = build_signed_post_body(
            "sync",
            &wk_extra,
            serde_json::to_value(&rec_extra).unwrap(),
            &sk_extra,
            &pk_extra,
            ws_extra.as_deref(),
        )
        .unwrap()
        .to_string();
        let (code, _, _) = route_relay_request(
            attacker_ip,
            "POST",
            "/v1/sync",
            &headers,
            body_extra.as_bytes(),
            &store,
        );
        assert_eq!(code, 429, "attacker IP exceeding sync cap must receive 429");

        // Another remote IP is unaffected.
        let body_other = build_signed_post_body(
            "sync",
            &wk_extra,
            serde_json::to_value(&rec_extra).unwrap(),
            &sk_extra,
            &pk_extra,
            ws_extra.as_deref(),
        )
        .unwrap()
        .to_string();
        let (code, _, _) = route_relay_request(
            other_ip,
            "POST",
            "/v1/sync",
            &headers,
            body_other.as_bytes(),
            &store,
        );
        assert_eq!(code, 200, "separate remote IP must not be blocked");

        // 2. Per-IP action entry cap for remote IP (32).
        for i in 0..MAX_ACTION_ENTRIES_PER_IP {
            let (_, _, wk, ws, sk, pk) = make_pair((i as u8) + 50);
            let act = SspActionRecord {
                chain: "flux".to_string(),
                path: "0-0".to_string(),
                wk_identity: wk.clone(),
                action: "tx".to_string(),
                payload: "deadbeef".to_string(),
                utxos: None,
            };
            let body = build_signed_post_body(
                "action",
                &wk,
                serde_json::to_value(&act).unwrap(),
                &sk,
                &pk,
                ws.as_deref(),
            )
            .unwrap()
            .to_string();
            let (code, _, _) = route_relay_request(
                attacker_ip,
                "POST",
                "/v1/action",
                &headers,
                body.as_bytes(),
                &store,
            );
            assert_eq!(code, 200, "action {i} should succeed");
        }
        let (_, _, wk_a, ws_a, sk_a, pk_a) = make_pair(201);
        let act_over = SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: wk_a.clone(),
            action: "tx".to_string(),
            payload: "deadbeef".to_string(),
            utxos: None,
        };
        let body_over = build_signed_post_body(
            "action",
            &wk_a,
            serde_json::to_value(&act_over).unwrap(),
            &sk_a,
            &pk_a,
            ws_a.as_deref(),
        )
        .unwrap()
        .to_string();
        let (code, _, _) = route_relay_request(
            attacker_ip,
            "POST",
            "/v1/action",
            &headers,
            body_over.as_bytes(),
            &store,
        );
        assert_eq!(
            code, 429,
            "attacker IP exceeding action cap must receive 429"
        );
    }

    #[test]
    fn relay_client_refuses_http_redirects() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (redirect_addr, hit_target) = rt.block_on(async {
            let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target_addr = target_listener.local_addr().unwrap();
            let hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hit_clone = Arc::clone(&hit);
            tokio::spawn(async move {
                if let Ok((mut s, _)) = target_listener.accept().await {
                    hit_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                    let _ = s
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                        .await;
                }
            });

            let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let redirect_addr = redirect_listener.local_addr().unwrap();
            tokio::spawn(async move {
                if let Ok((mut s, _)) = redirect_listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                }
            });
            (redirect_addr, hit)
        });

        let base_url = format!("http://{redirect_addr}");
        let wallet = SspVaultState::from_seed(&[0x61; 32], Some(&base_url)).unwrap();
        let client = SspRelayClient::new(&base_url);
        let err = client
            .poll_sync(&wallet)
            .expect_err("client must reject 302 redirect");
        assert!(err.contains("302"), "expected HTTP 302 error, got: {err}");
        assert!(
            !hit_target.load(std::sync::atomic::Ordering::SeqCst),
            "redirect target must never receive signed request"
        );
    }

    #[test]
    fn relay_proxy_privacy_guard_allows_only_loopback_when_proxy_active() {
        // Only literal IP loopback endpoints that never invoke OS DNS or minreq's `[::1]`
        // parser bug are allowed under --tor/--proxy privacy mode (B-L1).
        for allowed in [
            "http://127.0.0.1:3080",
            "https://127.0.0.1:3080",
            "http://[::1]:3080",
        ] {
            assert!(
                ensure_relay_allowed_under_proxy_with_flag(allowed, true).is_ok(),
                "expected literal loopback URL to be allowed under proxy: {allowed}"
            );
        }

        // Remote relays, hostnames (`localhost`), unbracketed `::1`, and `https://[::1]`
        // (which would trigger minreq 3.0.0's `[` DNS query) must be blocked before any socket.
        for blocked in [
            "https://relay.sspwallet.io",
            "https://relay.sspwallet.io/v1/sync",
            "https://127.0.0.1@relay.sspwallet.io",
            "http://localhost:3080",
            "https://LOCALHOST:3080/v1/sync",
            "https://[::1]:3080",
            "http://::1",
            "http://localhost.evil.example:3080",
            "https://[::1]evil.example",
            "",
        ] {
            let err = ensure_relay_allowed_under_proxy_with_flag(blocked, true).expect_err(
                &format!("expected URL to be rejected under proxy: {blocked}"),
            );
            assert!(
                err.contains("--tor/--proxy privacy mode")
                    && err.contains("--ssp-relay-server 127.0.0.1:3080"),
                "unexpected error for {blocked}: {err}"
            );
        }

        // When privacy proxy mode is inactive, remote relays are permitted.
        assert!(
            ensure_relay_allowed_under_proxy_with_flag("https://relay.sspwallet.io", false).is_ok()
        );
        // Exercise public wrapper with loopback URL.
        assert!(ensure_relay_allowed_under_proxy("http://127.0.0.1:3080").is_ok());
        // Direct parser never routes bracketed IPv6 into minreq.
        assert!(send_relay_http_request("GET", "https://[::1]:3080/v1/health", &[], None).is_err());
    }

    #[test]
    fn relay_m15_field_caps_byte_quotas_per_ip_conn_cap_and_txrejected_sanitization() {
        // 1. C-L16: txrejected payload is sanitized and truncated (no ANSI/OSC/BiDi injection).
        let dirty_rejected = SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: "bc1qtest".to_string(),
            action: "txrejected".to_string(),
            payload: format!("\x1b]52;c;ZWFzdA==\x07\u{202E}{}", "R".repeat(400)),
            utxos: None,
        };
        match classify_tx_action_response(&dirty_rejected) {
            SspTxActionOutcome::Rejected(msg) => {
                assert!(!msg.contains('\x1b'));
                assert!(!msg.contains('\x07'));
                assert!(!msg.contains('\u{202E}'));
                assert!(msg.ends_with("..."));
                assert!(
                    msg.len()
                        <= "Rejected on SSP Key phone: ".len() + MAX_RELAY_ERROR_BODY_CHARS + 3
                );
            }
            other => panic!("expected Rejected, got {other:?}"),
        }

        // 2. M15: oversized record fields are rejected cleanly.
        let oversized_action = SspActionRecord {
            chain: "flux".to_string(),
            path: "0-0".to_string(),
            wk_identity: "bc1qtest".to_string(),
            action: "tx".to_string(),
            payload: "a".repeat(MAX_RELAY_ACTION_PAYLOAD_LEN + 1),
            utxos: None,
        };
        assert!(validate_action_record_bounds(&oversized_action).is_err());

        // 3. M15: per-IP stored byte quota (2 MiB) rejects excess storage while keeping other IPs unaffected.
        let mut store = RelayStore::default();
        let ip_a = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 42));
        let ip_b = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 43));
        store
            .try_adjust_stored_bytes(ip_a, 0, MAX_RELAY_STORED_BYTES_PER_IP)
            .expect("up to per-IP cap succeeds");
        let (code, _, _) = store
            .try_adjust_stored_bytes(ip_a, 0, 1)
            .expect_err("exceeding per-IP byte quota must return 429");
        assert_eq!(code, 429);
        store
            .try_adjust_stored_bytes(ip_b, 0, 1024)
            .expect("other IP unaffected");

        // 4. M15: per-IP concurrent connection cap (8) on remote IPv6 /64 prefix.
        let tracker = RelayPerIpConnTracker::new();
        let v6_a = normalize_peer_ip("2001:db8:cafe:1::1".parse().unwrap());
        let v6_b = normalize_peer_ip("2001:db8:cafe:1::9999".parse().unwrap());
        assert_eq!(v6_a, v6_b);
        let mut guards = Vec::new();
        for _ in 0..MAX_RELAY_CONNS_PER_IP {
            guards.push(tracker.try_acquire(v6_a).expect("within per-IP conn cap"));
        }
        assert!(
            tracker.try_acquire(v6_b).is_none(),
            "9th connection from same IPv6 /64 must be rejected"
        );
        drop(guards.pop());
        assert!(
            tracker.try_acquire(v6_b).is_some(),
            "dropping a guard frees a connection slot"
        );

        // 5. B-L1: direct loopback HTTP/1.1 client works on IPv6 [::1] without hitting minreq.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        if let Ok(bound_v6) = rt.block_on(spawn_ssp_relay_server(
            "[::1]:0".parse().unwrap(),
            shutdown_rx,
        )) {
            let v6_url = format!("http://[::1]:{}", bound_v6.port());
            let wallet = SspVaultState::from_seed(&[0x66; 32], Some(&v6_url)).unwrap();
            let client = SspRelayClient::new(&v6_url);
            let recs = client
                .poll_sync(&wallet)
                .expect("direct IPv6 loopback poll_sync must succeed without DNS");
            assert!(recs.is_empty());
            let _ = shutdown_tx.send(true);
        }
    }
}
