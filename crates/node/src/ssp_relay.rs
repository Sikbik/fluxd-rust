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
use std::net::SocketAddr;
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
    btc_p2pkh_address, btc_p2wsh_address, hex_decode, hex_encode, sign_btc_message,
    ssp_flux_chain_id, verify_btc_message, ExtendedPubKey, SspVaultState,
};

pub const RELAY_RECORD_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_RELAY_HTTP_BYTES: usize = 256 * 1024;
const RELAY_CLIENT_TIMEOUT_SECS: u64 = 12;
const MAX_RELAY_CONCURRENT_CONNS: usize = 64;
const MAX_RELAY_SYNC_ENTRIES: usize = 1024;
const MAX_RELAY_ACTION_ENTRIES: usize = 1024;
const MAX_RELAY_SYNC_RECORDS_PER_WALLET: usize = 16;
const MAX_RELAY_SEEN_NONCES: usize = 8192;
const RELAY_TIMESTAMP_SKEW_MS: u64 = 10 * 60 * 1000;
const RELAY_REQUEST_DEADLINE: Duration = Duration::from_secs(15);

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

/// Ensures remote SSP relay URLs use HTTPS (plaintext HTTP is only permitted for loopback).
pub fn validate_relay_url_security(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.starts_with("https://") {
        return Ok(());
    }
    let Some(rest) = trimmed.strip_prefix("http://") else {
        return Err("SSP relay URL must use https:// (or http:// on loopback only)".to_string());
    };
    let host_port = rest.split('/').next().unwrap_or("");
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    let is_loopback =
        host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
    if !is_loopback {
        return Err(format!(
            "refusing insecure plaintext http:// SSP relay URL '{trimmed}'; use https:// for remote relays"
        ));
    }
    Ok(())
}

fn extract_relay_url_host(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    let after_scheme = match trimmed.find("://") {
        Some(idx) => &trimmed[idx + 3..],
        None => trimmed,
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.is_empty() {
        return None;
    }
    if host_port == "::1" {
        return Some("::1");
    }
    if let Some(stripped) = host_port.strip_prefix('[') {
        let end = stripped.find(']')?;
        let rest = &stripped[end + 1..];
        if !rest.is_empty() && !rest.starts_with(':') {
            return None;
        }
        Some(&stripped[..end])
    } else {
        let host = host_port.split(':').next().unwrap_or("");
        if host.is_empty() {
            None
        } else {
            Some(host)
        }
    }
}

pub(crate) fn ensure_relay_allowed_under_proxy_with_flag(
    base_url: &str,
    proxy_active: bool,
) -> Result<(), String> {
    if !proxy_active {
        return Ok(());
    }
    let is_loopback = extract_relay_url_host(base_url).is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host == "127.0.0.1"
            || host == "::1"
            || host == "[::1]"
    });
    if is_loopback {
        return Ok(());
    }
    Err("Remote SSP relay is disabled while --tor/--proxy privacy mode is active to prevent clearnet IP/identity correlation; use a local --ssp-relay-server 127.0.0.1:3080 instead.".to_string())
}

/// Prevents clearnet SSP relay connections when `--tor` / `--proxy` privacy mode is active.
/// Only loopback relay endpoints (`127.0.0.1`, `::1`, `[::1]`, `localhost`) are permitted.
pub fn ensure_relay_allowed_under_proxy(base_url: &str) -> Result<(), String> {
    ensure_relay_allowed_under_proxy_with_flag(base_url, crate::configured_p2p_proxy().is_some())
}

// ---------------------------------------------------------------------------
// SSP Relay Client (works with https://relay.sspwallet.io OR custom/local relay)
// ---------------------------------------------------------------------------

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

        let mut req = minreq::get(&url)
            .with_timeout(RELAY_CLIENT_TIMEOUT_SECS)
            .with_follow_redirects(false)
            .with_max_redirects(0);
        for (k, v) in headers {
            req = req.with_header(k, v);
        }
        let resp = req
            .send()
            .map_err(|e| format!("SSP relay GET {url} failed: {e}"))?;

        if resp.status_code == 404 {
            return Ok(Vec::new());
        }
        if resp.status_code < 200 || resp.status_code >= 300 {
            return Err(format!(
                "SSP relay GET {path} returned HTTP {}: {}",
                resp.status_code,
                resp.as_str().unwrap_or("")
            ));
        }
        let text = resp
            .as_str()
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
        let resp = minreq::post(&url)
            .with_timeout(RELAY_CLIENT_TIMEOUT_SECS)
            .with_follow_redirects(false)
            .with_max_redirects(0)
            .with_header("content-type", "application/json")
            .with_body(signed.to_string())
            .send()
            .map_err(|e| format!("SSP relay POST {url} failed: {e}"))?;
        if resp.status_code < 200 || resp.status_code >= 300 {
            return Err(format!(
                "SSP relay POST /v1/sync returned HTTP {}: {}",
                resp.status_code,
                resp.as_str().unwrap_or("")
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
        let resp = minreq::post(&url)
            .with_timeout(RELAY_CLIENT_TIMEOUT_SECS)
            .with_follow_redirects(false)
            .with_max_redirects(0)
            .with_header("content-type", "application/json")
            .with_body(signed.to_string())
            .send()
            .map_err(|e| format!("SSP relay POST {url} failed: {e}"))?;
        if resp.status_code < 200 || resp.status_code >= 300 {
            return Err(format!(
                "SSP relay POST /v1/action returned HTTP {}: {}",
                resp.status_code,
                resp.as_str().unwrap_or("")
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
        let mut req = minreq::get(&url)
            .with_timeout(RELAY_CLIENT_TIMEOUT_SECS)
            .with_follow_redirects(false)
            .with_max_redirects(0);
        for (k, v) in headers {
            req = req.with_header(k, v);
        }
        let resp = req
            .send()
            .map_err(|e| format!("SSP relay GET {url} failed: {e}"))?;

        if resp.status_code == 404 {
            return Ok(None);
        }
        if resp.status_code < 200 || resp.status_code >= 300 {
            return Err(format!(
                "SSP relay GET {path} returned HTTP {}: {}",
                resp.status_code,
                resp.as_str().unwrap_or("")
            ));
        }
        let text = resp
            .as_str()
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
            let reason = if payload.is_empty() {
                "Rejected on SSP Key phone".to_string()
            } else {
                format!("Rejected on SSP Key phone: {payload}")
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
    let had_flux = vault.is_paired_flux();
    let flux_chain = ssp_flux_chain_id(network);

    // Pass 1: apply BTC identity pairing first so Flux records can be verified against it.
    for rec in &records {
        if rec.chain.eq_ignore_ascii_case("btc") && !rec.key_xpub.is_empty() {
            // Never allow relay responses to overwrite an already-established BTC cosigner pairing.
            if vault.key_btc_xpub.is_some() {
                continue;
            }
            if let Some(sig) = rec
                .key_xpub_signature
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let Ok(k_xpub) = ExtendedPubKey::from_base58(&rec.key_xpub) else {
                    continue;
                };
                let Ok(k_id_pub) = k_xpub.derive_child(10).and_then(|c| c.derive_child(0)) else {
                    continue;
                };
                if verify_btc_message(&rec.key_xpub, sig, &k_id_pub.pubkey).is_err() {
                    continue;
                }
            }
            if vault.pair_btc_key_xpub(&rec.key_xpub).is_ok() {
                out.changed = true;
            }
        }
    }

    // Pass 2: apply Flux cosigner pairing, requiring a valid `key_xpub_signature` from the
    // paired BTC key identity whenever BTC pairing is already pinned.
    for rec in &records {
        if (rec.chain.eq_ignore_ascii_case(flux_chain) || rec.chain.eq_ignore_ascii_case("flux"))
            && !rec.key_xpub.is_empty()
        {
            // Never allow relay responses to overwrite an already-established Flux cosigner pairing.
            if vault.key_flux_xpub.is_some() {
                continue;
            }
            if let Some(key_btc_str) = vault.key_btc_xpub.as_deref() {
                if let Some(expected_wk) = vault.wk_identity.as_deref() {
                    if rec.wk_identity != expected_wk {
                        log_warn!(
                            "SSP relay Flux sync record rejected: wkIdentity mismatch with paired vault"
                        );
                        continue;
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
                let Ok(k_btc) = ExtendedPubKey::from_base58(key_btc_str) else {
                    continue;
                };
                let Ok(k_id_pub) = k_btc.derive_child(10).and_then(|c| c.derive_child(0)) else {
                    continue;
                };
                if verify_btc_message(&rec.key_xpub, sig, &k_id_pub.pubkey).is_err() {
                    log_warn!("SSP relay Flux sync record rejected: invalid keyXpubSignature");
                    continue;
                }
            } else if rec
                .key_xpub_signature
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_some()
            {
                // Cannot verify signature before BTC key identity is paired.
                continue;
            }
            if vault.pair_flux_key_xpub(&rec.key_xpub, network).is_ok() {
                out.changed = true;
            }
        }
    }

    out.paired_btc_now = !had_btc && vault.is_paired_identity();
    out.paired_flux_now = !had_flux && vault.is_paired_flux();

    if auto_request_flux
        && out.paired_btc_now
        && !vault.is_paired_flux()
        && client.request_flux_chain_sync(vault, network).is_ok()
    {
        out.requested_flux_one_tap = true;
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Built-In Pure-Rust Self-Hosted SSP Relay Server (Zero Node.js / Zero MongoDB)
// ---------------------------------------------------------------------------

struct StoredSync {
    records: Vec<SspSyncRecord>,
    wk_identity: String,
    authenticated: bool,
    expires_at: Instant,
}

struct StoredAction {
    record: SspActionRecord,
    expires_at: Instant,
}

#[derive(Default)]
struct RelayStore {
    syncs: HashMap<String, StoredSync>,
    actions: HashMap<String, StoredAction>,
    seen_nonces: HashMap<String, u64>,
    seen_nonces_by_expiry: BTreeSet<(u64, u64, String)>,
    nonce_seq: u64,
}

impl RelayStore {
    fn sweep_expired_at(&mut self, now_instant: Instant, now_ms: u64) {
        self.syncs.retain(|_, v| v.expires_at > now_instant);
        self.actions.retain(|_, v| v.expires_at > now_instant);
        while let Some((exp, _, _)) = self.seen_nonces_by_expiry.first() {
            if *exp >= now_ms {
                break;
            }
            if let Some((_, _, key)) = self.seen_nonces_by_expiry.pop_first() {
                self.seen_nonces.remove(&key);
            }
        }
    }

    fn record_nonce(
        &mut self,
        identity: &str,
        nonce: &str,
        signed_timestamp_ms: u64,
    ) -> Result<(), String> {
        self.record_nonce_at(identity, nonce, signed_timestamp_ms, now_millis())
    }

    fn record_nonce_at(
        &mut self,
        identity: &str,
        nonce: &str,
        signed_timestamp_ms: u64,
        now_ms: u64,
    ) -> Result<(), String> {
        self.sweep_expired_at(Instant::now(), now_ms);
        let key = format!("{identity}:{nonce}");
        if self.seen_nonces.contains_key(&key) {
            return Err("auth nonce replay detected".to_string());
        }
        while self.seen_nonces.len() >= MAX_RELAY_SEEN_NONCES {
            let Some((_, _, oldest_key)) = self.seen_nonces_by_expiry.pop_first() else {
                break;
            };
            self.seen_nonces.remove(&oldest_key);
        }
        let expires_at_ms = signed_timestamp_ms.saturating_add(RELAY_TIMESTAMP_SKEW_MS);
        let seq = self.nonce_seq;
        self.nonce_seq = self.nonce_seq.wrapping_add(1);
        self.seen_nonces.insert(key.clone(), expires_at_ms);
        self.seen_nonces_by_expiry.insert((expires_at_ms, seq, key));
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
                        Ok((mut stream, _peer)) => {
                            let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                                tokio::spawn(async move {
                                    let _ = send_json_response(
                                        &mut stream,
                                        503,
                                        "Service Unavailable",
                                        json!({"status": "error", "message": "relay busy"}),
                                    )
                                    .await;
                                });
                                continue;
                            };
                            let store = Arc::clone(&store);
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _ = handle_relay_connection(stream, store).await;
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
    store: Arc<Mutex<RelayStore>>,
) -> Result<(), ()> {
    let deadline = tokio::time::Instant::now() + RELAY_REQUEST_DEADLINE;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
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
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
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
        let _ = stream.write_all(resp.as_bytes()).await;
        return Ok(());
    }

    let (status_code, status_text, body) =
        route_relay_request(method, path, &headers, body_bytes, &store);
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
    stream.write_all(resp.as_bytes()).await.map_err(|_| ())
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
    method: &str,
    path: &str,
    headers: &HashMap<String, String>,
    body_bytes: &[u8],
    store: &Arc<Mutex<RelayStore>>,
) -> (u16, &'static str, Value) {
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
            if let Err(err) = guard.record_nonce(id, &nonce, signed_ts) {
                return (
                    401,
                    "Unauthorized",
                    json!({ "status": "error", "message": err }),
                );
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
            if let Err(err) = guard.record_nonce(id, &nonce, signed_ts) {
                return (
                    401,
                    "Unauthorized",
                    json!({ "status": "error", "message": err }),
                );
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
        if let Err(err) = guard.record_nonce(&record.wk_identity, &nonce, signed_ts) {
            return (
                401,
                "Unauthorized",
                json!({ "status": "error", "message": err }),
            );
        }
        if !guard.syncs.contains_key(&record.wallet_identity)
            && guard.syncs.len() >= MAX_RELAY_SYNC_ENTRIES
        {
            return (
                503,
                "Service Unavailable",
                json!({ "status": "error", "message": "relay sync capacity reached" }),
            );
        }
        if let Some(existing) = guard.syncs.get(&record.wallet_identity) {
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
        }
        let entry = guard
            .syncs
            .entry(record.wallet_identity.clone())
            .or_insert_with(|| StoredSync {
                records: Vec::new(),
                wk_identity: record.wk_identity.clone(),
                authenticated: true,
                expires_at: Instant::now() + RELAY_RECORD_TTL,
            });
        entry.records.retain(|r| r.chain != record.chain);
        if entry.records.len() >= MAX_RELAY_SYNC_RECORDS_PER_WALLET {
            return (
                400,
                "Bad Request",
                json!({ "status": "error", "message": "too many sync chains for wallet" }),
            );
        }
        entry.records.push(record);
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
        if let Err(err) = guard.record_nonce(&record.wk_identity, &nonce, signed_ts) {
            return (
                401,
                "Unauthorized",
                json!({ "status": "error", "message": err }),
            );
        }
        if !guard.actions.contains_key(&record.wk_identity)
            && guard.actions.len() >= MAX_RELAY_ACTION_ENTRIES
        {
            return (
                503,
                "Service Unavailable",
                json!({ "status": "error", "message": "relay action capacity reached" }),
            );
        }
        guard.actions.insert(
            record.wk_identity.clone(),
            StoredAction {
                record,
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
        assert!(!outcome.paired_flux_now);
        assert!(
            outcome.requested_flux_one_tap,
            "should auto-send one-tap chainsyncrequest for Flux"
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

        // 5. Legitimate Flux sync signed by the paired phone's BTC identity key succeeds.
        let valid_flux = SspSyncRecord {
            key_xpub: legit_phone.wallet_flux_xpub.clone(),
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
        assert_eq!(
            victim_wallet.key_flux_xpub.as_deref(),
            Some(legit_phone.wallet_flux_xpub.as_str())
        );

        let _ = shutdown_tx.send(true);
    }

    #[test]
    fn relay_nonce_cache_covers_skew_window_and_evicts_oldest_under_load() {
        let mut store = RelayStore::default();
        let base_now_ms: u64 = 1_750_000_000_000;

        // 1. Fast-clock client signs a request 9 minutes ahead of server time (within 10m skew).
        // The request remains timestamp-valid until `signed_ts + 10m = base_now + 19m`.
        let fast_signed_ts = base_now_ms + 9 * 60 * 1000;
        store
            .record_nonce_at("id1", "fast-nonce", fast_signed_ts, base_now_ms)
            .expect("initial accept");

        // Replaying at +15 minutes (beyond old 10m TTL, still within fast_signed_ts + 10m) MUST fail.
        let at_15m = base_now_ms + 15 * 60 * 1000;
        assert!(
            store
                .record_nonce_at("id1", "fast-nonce", fast_signed_ts, at_15m)
                .is_err(),
            "fast-clock nonce must stay cached across full 20-minute window"
        );

        // Even at exact boundary `fast_signed_ts + RELAY_TIMESTAMP_SKEW_MS`, replay is still blocked.
        let at_boundary = fast_signed_ts + RELAY_TIMESTAMP_SKEW_MS;
        assert!(store
            .record_nonce_at("id1", "fast-nonce", fast_signed_ts, at_boundary)
            .is_err());

        // Past `fast_signed_ts + RELAY_TIMESTAMP_SKEW_MS`, entry is expired & purged.
        store
            .record_nonce_at("id1", "fast-nonce", fast_signed_ts, at_boundary + 1)
            .expect("expired nonce swept");

        // 2. Eviction under load: fill cache to MAX_RELAY_SEEN_NONCES (8192), then insert more.
        let mut load_store = RelayStore::default();
        let t0 = base_now_ms;
        for i in 0..MAX_RELAY_SEEN_NONCES {
            let signed_ts = t0 + (i as u64);
            load_store
                .record_nonce_at("user", &format!("n{i}"), signed_ts, t0)
                .expect("fill cache");
        }
        assert_eq!(load_store.seen_nonces.len(), MAX_RELAY_SEEN_NONCES);
        assert_eq!(
            load_store.seen_nonces_by_expiry.len(),
            MAX_RELAY_SEEN_NONCES
        );

        // Inserting new nonces past 8192 must succeed by evicting earliest-expiry entries,
        // rather than failing all legitimate users.
        let newer_ts = t0 + (MAX_RELAY_SEEN_NONCES as u64) + 10;
        load_store
            .record_nonce_at("legit", "fresh-after-cap", newer_ts, t0)
            .expect("must evict oldest instead of rejecting legitimate user");
        assert_eq!(load_store.seen_nonces.len(), MAX_RELAY_SEEN_NONCES);
        assert!(!load_store.seen_nonces.contains_key("user:n0"));
        assert!(load_store.seen_nonces.contains_key("legit:fresh-after-cap"));
        assert!(load_store
            .record_nonce_at("legit", "fresh-after-cap", newer_ts, t0)
            .is_err());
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
        // Loopback endpoints are always allowed under --tor/--proxy privacy mode.
        for allowed in [
            "http://127.0.0.1:3080",
            "https://127.0.0.1:3080",
            "http://localhost:3080",
            "https://LOCALHOST:3080/v1/sync",
            "http://[::1]:3080",
            "https://[::1]:3080",
            "http://::1",
        ] {
            assert!(
                ensure_relay_allowed_under_proxy_with_flag(allowed, true).is_ok(),
                "expected loopback URL to be allowed under proxy: {allowed}"
            );
        }

        // Remote relays (including userinfo/suffix spoofing) must be blocked before opening a socket.
        for blocked in [
            "https://relay.sspwallet.io",
            "https://relay.sspwallet.io/v1/sync",
            "https://127.0.0.1@relay.sspwallet.io",
            "http://localhost.evil.example:3080",
            "https://[::1]evil.example",
            "",
        ] {
            let err = ensure_relay_allowed_under_proxy_with_flag(blocked, true)
                .expect_err(&format!("expected remote URL to be rejected: {blocked}"));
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
    }
}
