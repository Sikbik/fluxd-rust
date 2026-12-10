//! Opportunistic v2 Encrypted P2P Transport (`P2pTransport`).
//!
//! Inspired by BIP 324, provides an async transport layer over `tokio::net::TcpStream`
//! (compatible with both direct TCP and SOCKS5-proxied Tor streams) that transparently handles:
//! - Opportunistic v2 initiator & responder handshakes (ephemeral 33-byte compressed secp256k1
//!   ECDH + HKDF-SHA256 + ChaCha20-Poly1305 AEAD, bounded random garbage, 16-byte HKDF garbage
//!   terminators, garbage-authenticated encrypted version packets, and decoy packet support;
//!   ElligatorSwift wire-indistinguishability is planned as a future enhancement)
//! - Seamless responder auto-detection of v1 cleartext peers by checking the first 4 bytes against
//!   the active Flux network magic (`Mainnet` / `Testnet` / `Regtest`)
//! - Compact 1-byte BIP 324 short-ID message framing with `0x00` + 12-byte ASCII fallback
//! - Cancel-safe `read_message` framing for both v1 and v2 (safe inside `tokio::select!`)
//! - Strict DoS bounds on handshake garbage (`MAX_GARBAGE_LEN = 4095`), consecutive decoy packets,
//!   and incremental read-buffer allocation

use std::fmt;

use fluxd_primitives::hash::sha256d;
use rand::RngCore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{timeout, timeout_at, Duration, Instant};

use crate::bip324::{
    Bip324Handshake, Bip324Session, FsPacketCipher, Role, LENGTH_FIELD_LEN, MAX_PACKET_PAYLOAD_LEN,
};

pub use crate::bip324::{
    format_session_id_hex, format_session_id_prefix, GARBAGE_TERMINATOR_LEN, MAX_GARBAGE_LEN,
    NODE_P2P_V2, PUBKEY_LEN,
};

/// Maximum consecutive decoy packets tolerated before disconnecting a peer (anti-DoS cap).
pub const MAX_CONSECUTIVE_DECOYS: usize = 32;
/// Maximum permitted decrypted payload length for a BIP 324 decoy packet (4 KiB).
pub const MAX_V2_DECOY_PAYLOAD_LEN: usize = 4096;
/// Maximum payload bytes accepted in a BIP 324 transport version handshake packet.
pub const MAX_HANDSHAKE_VERSION_PACKET_LEN: usize = 4096;
/// Default upper bound for randomly sampled initiator/responder handshake garbage bytes.
pub const DEFAULT_HANDSHAKE_GARBAGE_MAX: usize = 255;
/// Fast probe timeout for opportunistic outbound v2 handshakes over direct TCP.
pub const V2_PROBE_TIMEOUT_SECS: u64 = 3;
/// Probe timeout for opportunistic outbound v2 handshakes over SOCKS5/Tor proxies.
pub const V2_PROXY_HANDSHAKE_TIMEOUT_SECS: u64 = 10;
/// Handshake timeout when `--v2-only` is enforced over direct TCP.
pub const V2_STRICT_HANDSHAKE_TIMEOUT_SECS: u64 = 8;
/// Handshake timeout when `--v2-only` is enforced over SOCKS5/Tor proxies.
pub const V2_STRICT_PROXY_HANDSHAKE_TIMEOUT_SECS: u64 = 20;

const SEND_TIMEOUT_SECS: u64 = 10;
const MAX_BLOCK_PAYLOAD_SIZE: usize = 2_000_000 + 4_096;
const READ_BUF_SHRINK_THRESHOLD: usize = 256 * 1024;
const READ_BUF_COMPACT_THRESHOLD: usize = 64 * 1024;
const READ_BUF_CHUNK_RESERVE: usize = 64 * 1024;
const HANDSHAKE_READ_CHUNK_LEN: usize = 1024;

/// Active transport framing protocol for a connected P2P peer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TransportVersion {
    #[default]
    V1,
    V2,
}

impl TransportVersion {
    pub fn as_str(self) -> &'static str {
        match self {
            TransportVersion::V1 => "v1",
            TransportVersion::V2 => "v2",
        }
    }
}

/// Outbound connection transport negotiation preference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportPreference {
    /// Connect directly using legacy v1 cleartext framing.
    V1Only,
    /// Attempt BIP 324 v2 first; on clean failure against legacy v1 peers, fall back to v1.
    V2WithV1Fallback,
    /// Require BIP 324 v2 encrypted transport; never downgrade to v1 cleartext.
    V2Only,
}

/// Optional tuning knobs for BIP 324 handshakes (used in production defaults and tests).
#[derive(Clone, Debug)]
pub struct V2HandshakeConfig {
    pub timeout: Duration,
    /// Explicit garbage length (`0..=MAX_GARBAGE_LEN`), or `None` for random `0..=255` bytes.
    pub garbage_len: Option<usize>,
    /// When `true`, sends one encrypted decoy packet before the transport version packet.
    pub send_initial_decoy: bool,
}

impl V2HandshakeConfig {
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            timeout,
            garbage_len: None,
            send_initial_decoy: false,
        }
    }
}

/// Structured error returned by the BIP 324 initiator handshake so callers can distinguish
/// legacy v1 fallback cases from post-authentication protocol/MITM violations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum V2HandshakeError {
    /// The remote peer immediately sent the active 4-byte Flux v1 network magic.
    PeerIsV1,
    /// The handshake failed before garbage-terminator authentication (EOF, reset, timeout,
    /// or non-v2 remote bytes) and is eligible for opportunistic v1 fallback.
    FallbackEligible(String),
    /// The remote peer proved knowledge of the ECDH secret (matched the 16-byte garbage
    /// terminator) but then failed AEAD or handshake framing validation.
    ProtocolViolation(String),
}

impl V2HandshakeError {
    pub fn allows_v1_fallback(&self) -> bool {
        matches!(self, Self::PeerIsV1 | Self::FallbackEligible(_))
    }
}

impl fmt::Display for V2HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PeerIsV1 => write!(f, "remote peer responded with v1 network magic"),
            Self::FallbackEligible(msg) => write!(f, "{msg}"),
            Self::ProtocolViolation(msg) => write!(f, "BIP 324 protocol violation: {msg}"),
        }
    }
}

/// BIP 324 1-byte short message ID table (1-indexed: ID `1` is `SHORT_MESSAGE_IDS[0]`).
///
/// IDs `1..=27` follow the standard BIP 324 ordering; IDs `28..=31` add compact encodings for
/// BIP 155 (`addrv2`, `sendaddrv2`) and Flux compact header sync (`cmpheaders`, `getcmpheaders`).
/// All other commands (`version`, `verack`, `getaddr`, FluxNode commands, etc.) use the
/// `0x00` + 12-byte right-zero-padded ASCII fallback encoding.
pub const SHORT_MESSAGE_IDS: [&str; 31] = [
    "addr",          // 1
    "block",         // 2
    "blocktxn",      // 3
    "cmpctblock",    // 4
    "feefilter",     // 5
    "filteradd",     // 6
    "filterclear",   // 7
    "filterload",    // 8
    "getblocks",     // 9
    "getblocktxn",   // 10
    "getdata",       // 11
    "getheaders",    // 12
    "headers",       // 13
    "inv",           // 14
    "mempool",       // 15
    "merkleblock",   // 16
    "notfound",      // 17
    "ping",          // 18
    "pong",          // 19
    "sendcmpct",     // 20
    "tx",            // 21
    "getcfilters",   // 22
    "cfilter",       // 23
    "getcfheaders",  // 24
    "cfheaders",     // 25
    "getcfcheckpt",  // 26
    "cfcheckpt",     // 27
    "addrv2",        // 28
    "sendaddrv2",    // 29
    "cmpheaders",    // 30
    "getcmpheaders", // 31
];

/// Maps a P2P command string to its 1-byte BIP 324 short ID (`1..=31`), if assigned.
pub fn command_to_short_id(command: &str) -> Option<u8> {
    match command {
        "addr" => Some(1),
        "block" => Some(2),
        "blocktxn" => Some(3),
        "cmpctblock" => Some(4),
        "feefilter" => Some(5),
        "filteradd" => Some(6),
        "filterclear" => Some(7),
        "filterload" => Some(8),
        "getblocks" => Some(9),
        "getblocktxn" => Some(10),
        "getdata" => Some(11),
        "getheaders" => Some(12),
        "headers" => Some(13),
        "inv" => Some(14),
        "mempool" => Some(15),
        "merkleblock" => Some(16),
        "notfound" => Some(17),
        "ping" => Some(18),
        "pong" => Some(19),
        "sendcmpct" => Some(20),
        "tx" => Some(21),
        "getcfilters" => Some(22),
        "cfilter" => Some(23),
        "getcfheaders" => Some(24),
        "cfheaders" => Some(25),
        "getcfcheckpt" => Some(26),
        "cfcheckpt" => Some(27),
        "addrv2" => Some(28),
        "sendaddrv2" => Some(29),
        "cmpheaders" => Some(30),
        "getcmpheaders" => Some(31),
        _ => None,
    }
}

/// Maps a 1-byte BIP 324 short ID (`1..=31`) back to its P2P command name.
pub fn short_id_to_command(id: u8) -> Option<&'static str> {
    if id == 0 {
        return None;
    }
    SHORT_MESSAGE_IDS.get(usize::from(id - 1)).copied()
}

/// Encodes `(command, payload)` into BIP 324 application packet contents:
/// - `[short_id] || payload` for commands in `SHORT_MESSAGE_IDS`
/// - `[0x00] || [12-byte zero-padded ASCII command] || payload` for all other commands
pub fn encode_v2_contents(command: &str, payload: &[u8]) -> Result<Vec<u8>, String> {
    if let Some(short_id) = command_to_short_id(command) {
        let mut out = Vec::with_capacity(1 + payload.len());
        out.push(short_id);
        out.extend_from_slice(payload);
        return Ok(out);
    }
    let cmd_bytes = command.as_bytes();
    if cmd_bytes.is_empty() || cmd_bytes.len() > 12 {
        return Err("invalid BIP 324 command length".to_string());
    }
    if !cmd_bytes.iter().all(|b| (0x20..=0x7e).contains(b)) {
        return Err("non-ASCII character in BIP 324 command".to_string());
    }
    let mut out = Vec::with_capacity(13 + payload.len());
    out.push(0x00);
    let mut padded = [0u8; 12];
    padded[..cmd_bytes.len()].copy_from_slice(cmd_bytes);
    out.extend_from_slice(&padded);
    out.extend_from_slice(payload);
    Ok(out)
}

/// Decodes BIP 324 application packet contents back into `(command, payload)`.
pub fn decode_v2_contents(contents: &[u8]) -> Result<(String, Vec<u8>), String> {
    let Some(&first) = contents.first() else {
        return Err("empty BIP 324 message contents".to_string());
    };
    if first == 0x00 {
        if contents.len() < 13 {
            return Err("truncated BIP 324 long message header".to_string());
        }
        let raw_cmd = &contents[1..13];
        let cmd_end = raw_cmd.iter().position(|&b| b == 0).unwrap_or(12);
        if cmd_end == 0 {
            return Err("empty BIP 324 long message command".to_string());
        }
        if !raw_cmd[cmd_end..].iter().all(|&b| b == 0) {
            return Err("non-zero padding after NUL in BIP 324 command".to_string());
        }
        let cmd_slice = &raw_cmd[..cmd_end];
        if !cmd_slice.iter().all(|b| (0x20..=0x7e).contains(b)) {
            return Err("invalid ASCII byte in BIP 324 command".to_string());
        }
        let command = std::str::from_utf8(cmd_slice)
            .map_err(|_| "invalid UTF-8 in BIP 324 command".to_string())?
            .to_string();
        Ok((command, contents[13..].to_vec()))
    } else {
        let command = short_id_to_command(first)
            .ok_or_else(|| format!("unknown BIP 324 short message id {first}"))?;
        Ok((command.to_string(), contents[1..].to_vec()))
    }
}

/// Unified P2P transport transparently supporting both legacy v1 cleartext and BIP 324 v2
/// encrypted streams over `tokio::net::TcpStream`.
pub enum P2pTransport {
    V1 {
        stream: TcpStream,
        read_buf: Vec<u8>,
        read_pos: usize,
    },
    V2 {
        stream: TcpStream,
        cipher: Bip324Session,
        read_buf: Vec<u8>,
        read_pos: usize,
        session_id: [u8; 32],
        consecutive_decoys: usize,
    },
}

impl P2pTransport {
    pub fn from_v1(stream: TcpStream) -> Self {
        Self::V1 {
            stream,
            read_buf: Vec::new(),
            read_pos: 0,
        }
    }

    pub fn from_v1_buffered(stream: TcpStream, initial_bytes: &[u8]) -> Self {
        Self::V1 {
            stream,
            read_buf: initial_bytes.to_vec(),
            read_pos: 0,
        }
    }

    pub fn set_nodelay(&self, nodelay: bool) {
        let stream = match self {
            Self::V1 { stream, .. } | Self::V2 { stream, .. } => stream,
        };
        let _ = stream.set_nodelay(nodelay);
    }

    pub fn protocol_version(&self) -> TransportVersion {
        match self {
            Self::V1 { .. } => TransportVersion::V1,
            Self::V2 { .. } => TransportVersion::V2,
        }
    }

    pub fn session_id(&self) -> Option<[u8; 32]> {
        match self {
            Self::V1 { .. } => None,
            Self::V2 { session_id, .. } => Some(*session_id),
        }
    }

    pub fn session_id_prefix(&self) -> Option<String> {
        self.session_id().map(|id| format_session_id_prefix(&id))
    }

    #[cfg(test)]
    pub fn read_buf_stats(&self) -> (usize, usize, usize) {
        match self {
            Self::V1 {
                read_buf, read_pos, ..
            }
            | Self::V2 {
                read_buf, read_pos, ..
            } => (*read_pos, read_buf.len(), read_buf.capacity()),
        }
    }

    #[cfg(test)]
    pub fn v2_rekey_epochs(&self) -> Option<(u64, u64)> {
        match self {
            Self::V1 { .. } => None,
            Self::V2 { cipher, .. } => Some((cipher.send.rekey_epoch(), cipher.recv.rekey_epoch())),
        }
    }

    /// Performs the BIP 324 initiator handshake over `stream`.
    pub async fn connect_v2(
        stream: TcpStream,
        magic: [u8; 4],
        handshake_timeout: Duration,
    ) -> Result<Self, V2HandshakeError> {
        Self::connect_v2_with_config(
            stream,
            magic,
            V2HandshakeConfig::with_timeout(handshake_timeout),
        )
        .await
    }

    /// Performs the BIP 324 initiator handshake with explicit configuration.
    pub async fn connect_v2_with_config(
        mut stream: TcpStream,
        magic: [u8; 4],
        config: V2HandshakeConfig,
    ) -> Result<Self, V2HandshakeError> {
        let _ = stream.set_nodelay(true);
        let deadline = Instant::now() + config.timeout;

        let init_garbage = sample_handshake_garbage(config.garbage_len)
            .map_err(V2HandshakeError::ProtocolViolation)?;
        let init_hs = Bip324Handshake::new(magic, Role::Initiator)
            .map_err(|err| V2HandshakeError::ProtocolViolation(err.to_string()))?;
        let init_pk = init_hs.local_public_key();

        // Flight 1: Initiator ephemeral public key (33 bytes, first 4 bytes != magic) + garbage.
        let mut flight1 = Vec::with_capacity(PUBKEY_LEN + init_garbage.len());
        flight1.extend_from_slice(&init_pk);
        flight1.extend_from_slice(&init_garbage);
        write_all_deadline(&mut stream, &flight1, deadline)
            .await
            .map_err(V2HandshakeError::FallbackEligible)?;

        let mut read_buf = Vec::with_capacity(HANDSHAKE_READ_CHUNK_LEN);
        let mut read_pos = 0usize;

        // Read first 4 bytes of responder flight; if it starts with Flux v1 magic, fail fast
        // so the caller can immediately fall back to v1 cleartext without waiting.
        ensure_buffered_deadline(&mut stream, &mut read_buf, read_pos, 4, deadline)
            .await
            .map_err(V2HandshakeError::FallbackEligible)?;
        if read_buf[read_pos..read_pos + 4] == magic {
            return Err(V2HandshakeError::PeerIsV1);
        }

        ensure_buffered_deadline(&mut stream, &mut read_buf, read_pos, PUBKEY_LEN, deadline)
            .await
            .map_err(V2HandshakeError::FallbackEligible)?;
        let mut resp_pk = [0u8; PUBKEY_LEN];
        resp_pk.copy_from_slice(&read_buf[read_pos..read_pos + PUBKEY_LEN]);
        read_pos += PUBKEY_LEN;
        compact_read_buf_after_consume(&mut read_buf, &mut read_pos);

        let mut session = init_hs
            .complete(&resp_pk)
            .map_err(|err| V2HandshakeError::FallbackEligible(err.to_string()))?;

        // Flight 3: Initiator garbage terminator + optional decoy + encrypted version packet
        // (with initiator garbage authenticated as AAD on the first packet).
        let flight3 = build_terminator_and_version_flight(
            &mut session,
            &init_garbage,
            config.send_initial_decoy,
        )
        .map_err(V2HandshakeError::ProtocolViolation)?;
        write_all_deadline(&mut stream, &flight3, deadline)
            .await
            .map_err(V2HandshakeError::FallbackEligible)?;

        // Scan responder's bounded garbage until its 16-byte HKDF garbage terminator.
        let resp_garbage = read_garbage_until_terminator(
            &mut stream,
            &mut read_buf,
            &mut read_pos,
            &session.recv_garbage_terminator,
            deadline,
        )
        .await
        .map_err(V2HandshakeError::FallbackEligible)?;

        // Terminator matched => remote knows the ECDH secret; any subsequent failure is a
        // protocol/integrity violation rather than a legacy v1 fallback case.
        read_and_authenticate_version_packet(
            &mut stream,
            &mut read_buf,
            &mut read_pos,
            &mut session.recv,
            &resp_garbage,
            deadline,
        )
        .await
        .map_err(V2HandshakeError::ProtocolViolation)?;

        let session_id = session.session_id;
        Ok(Self::V2 {
            stream,
            cipher: session,
            read_buf,
            read_pos,
            session_id,
            consecutive_decoys: 0,
        })
    }

    /// Accepts an inbound TCP connection, auto-detecting v1 cleartext (matching the active 4-byte
    /// network magic) vs BIP 324 v2 encrypted handshake.
    pub async fn accept(
        stream: TcpStream,
        magic: [u8; 4],
        v2_enabled: bool,
        v2_only: bool,
        handshake_timeout: Duration,
    ) -> Result<Self, String> {
        Self::accept_with_config(
            stream,
            magic,
            v2_enabled,
            v2_only,
            V2HandshakeConfig::with_timeout(handshake_timeout),
        )
        .await
    }

    /// Accepts an inbound TCP connection with explicit BIP 324 responder configuration.
    pub async fn accept_with_config(
        mut stream: TcpStream,
        magic: [u8; 4],
        v2_enabled: bool,
        v2_only: bool,
        config: V2HandshakeConfig,
    ) -> Result<Self, String> {
        let _ = stream.set_nodelay(true);
        if !v2_enabled {
            if v2_only {
                return Err("cannot enforce --v2-only when v2 transport is disabled".to_string());
            }
            return Ok(Self::from_v1(stream));
        }

        let deadline = Instant::now() + config.timeout;
        let mut read_buf = Vec::with_capacity(HANDSHAKE_READ_CHUNK_LEN);
        let mut read_pos = 0usize;

        // Read the first 4 bytes to distinguish v1 cleartext (network magic) from v2 handshake.
        ensure_buffered_deadline(&mut stream, &mut read_buf, read_pos, 4, deadline).await?;
        if read_buf[read_pos..read_pos + 4] == magic {
            if v2_only {
                return Err("v1 cleartext inbound connection rejected (--v2-only)".to_string());
            }
            return Ok(Self::V1 {
                stream,
                read_buf,
                read_pos,
            });
        }

        // Complete the v2 responder handshake: read initiator pubkey (remaining 29 bytes).
        ensure_buffered_deadline(&mut stream, &mut read_buf, read_pos, PUBKEY_LEN, deadline)
            .await?;
        let mut init_pk = [0u8; PUBKEY_LEN];
        init_pk.copy_from_slice(&read_buf[read_pos..read_pos + PUBKEY_LEN]);
        read_pos += PUBKEY_LEN;
        compact_read_buf_after_consume(&mut read_buf, &mut read_pos);

        let resp_hs = Bip324Handshake::new(magic, Role::Responder).map_err(str::to_string)?;
        let resp_pk = resp_hs.local_public_key();
        let mut session = resp_hs.complete(&init_pk).map_err(str::to_string)?;

        // Flight 2: Responder sends pubkey + bounded garbage + terminator + encrypted version
        // packet BEFORE waiting for initiator's garbage terminator (preventing handshake deadlock).
        let resp_garbage = sample_handshake_garbage(config.garbage_len)?;
        let resp_tail = build_terminator_and_version_flight(
            &mut session,
            &resp_garbage,
            config.send_initial_decoy,
        )?;
        let mut flight2 = Vec::with_capacity(PUBKEY_LEN + resp_garbage.len() + resp_tail.len());
        flight2.extend_from_slice(&resp_pk);
        flight2.extend_from_slice(&resp_garbage);
        flight2.extend_from_slice(&resp_tail);
        write_all_deadline(&mut stream, &flight2, deadline).await?;

        // Scan initiator's bounded garbage (strict max 4095 bytes + deadline) for its terminator.
        let init_garbage = read_garbage_until_terminator(
            &mut stream,
            &mut read_buf,
            &mut read_pos,
            &session.recv_garbage_terminator,
            deadline,
        )
        .await?;

        // Authenticate initiator's encrypted version packet (AAD = init_garbage on packet 0).
        read_and_authenticate_version_packet(
            &mut stream,
            &mut read_buf,
            &mut read_pos,
            &mut session.recv,
            &init_garbage,
            deadline,
        )
        .await?;

        let session_id = session.session_id;
        Ok(Self::V2 {
            stream,
            cipher: session,
            read_buf,
            read_pos,
            session_id,
            consecutive_decoys: 0,
        })
    }

    /// Writes one P2P message using either v1 framing or BIP 324 v2 encrypted framing.
    /// Returns the exact number of wire bytes written.
    pub async fn write_message(
        &mut self,
        magic: [u8; 4],
        command: &str,
        payload: &[u8],
    ) -> Result<usize, String> {
        match self {
            Self::V1 { stream, .. } => {
                let frame = encode_v1_frame(magic, command, payload)?;
                write_all_send_timeout(stream, &frame).await?;
                Ok(frame.len())
            }
            Self::V2 { stream, cipher, .. } => {
                let contents = encode_v2_contents(command, payload)?;
                let packet = cipher
                    .send
                    .encrypt_packet(&contents, b"", false)
                    .map_err(str::to_string)?;
                write_all_send_timeout(stream, &packet).await?;
                Ok(packet.len())
            }
        }
    }

    /// Writes an encrypted BIP 324 decoy packet (v2 only). Returns the wire bytes written.
    pub async fn write_decoy(&mut self, decoy_payload: &[u8]) -> Result<usize, String> {
        match self {
            Self::V1 { .. } => Err("decoy packets are only supported on BIP 324 v2".to_string()),
            Self::V2 { stream, cipher, .. } => {
                let packet = cipher
                    .send
                    .encrypt_packet(decoy_payload, b"", true)
                    .map_err(str::to_string)?;
                write_all_send_timeout(stream, &packet).await?;
                Ok(packet.len())
            }
        }
    }

    /// Cancel-safe message reader supporting both v1 cleartext and v2 encrypted framing
    /// (automatically skipping v2 decoy packets up to `MAX_CONSECUTIVE_DECOYS`).
    #[cfg(test)]
    pub async fn read_message(
        &mut self,
        magic: [u8; 4],
        max_payload: usize,
    ) -> Result<(String, Vec<u8>), String> {
        let (cmd, payload, _) = self.read_message_counted(magic, max_payload).await?;
        Ok((cmd, payload))
    }

    /// Cancel-safe message reader returning `(command, payload, total_wire_bytes_read)`.
    pub async fn read_message_counted(
        &mut self,
        magic: [u8; 4],
        max_payload: usize,
    ) -> Result<(String, Vec<u8>, usize), String> {
        match self {
            Self::V1 {
                stream,
                read_buf,
                read_pos,
            } => read_v1_message(stream, read_buf, read_pos, magic, max_payload).await,
            Self::V2 {
                stream,
                cipher,
                read_buf,
                read_pos,
                consecutive_decoys,
                ..
            } => {
                read_v2_message(
                    stream,
                    &mut cipher.recv,
                    read_buf,
                    read_pos,
                    consecutive_decoys,
                    max_payload,
                )
                .await
            }
        }
    }
}

fn encode_v1_frame(magic: [u8; 4], command: &str, payload: &[u8]) -> Result<Vec<u8>, String> {
    let cmd = command.as_bytes();
    if cmd.len() > 12 {
        return Err("command too long".to_string());
    }
    let mut header = Vec::with_capacity(24 + payload.len());
    header.extend_from_slice(&magic);
    let mut command_bytes = [0u8; 12];
    command_bytes[..cmd.len()].copy_from_slice(cmd);
    header.extend_from_slice(&command_bytes);
    header.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    let checksum = sha256d(payload);
    header.extend_from_slice(&checksum[..4]);
    header.extend_from_slice(payload);
    Ok(header)
}

async fn write_all_send_timeout(stream: &mut TcpStream, bytes: &[u8]) -> Result<(), String> {
    timeout(
        Duration::from_secs(SEND_TIMEOUT_SECS),
        stream.write_all(bytes),
    )
    .await
    .map_err(|_| "peer write timed out".to_string())?
    .map_err(|err| err.to_string())
}

async fn write_all_deadline(
    stream: &mut TcpStream,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    timeout_at(deadline, async {
        stream.write_all(bytes).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| "BIP 324 handshake write timed out".to_string())?
    .map_err(|err| err.to_string())
}

fn sample_handshake_garbage(explicit_len: Option<usize>) -> Result<Vec<u8>, String> {
    let len = match explicit_len {
        Some(len) if len > MAX_GARBAGE_LEN => {
            return Err(format!(
                "configured BIP 324 garbage length {len} exceeds MAX_GARBAGE_LEN ({MAX_GARBAGE_LEN})"
            ));
        }
        Some(len) => len,
        None => {
            let mut raw = [0u8; 1];
            rand::rngs::OsRng.fill_bytes(&mut raw);
            usize::from(raw[0]).min(DEFAULT_HANDSHAKE_GARBAGE_MAX)
        }
    };
    let mut garbage = vec![0u8; len];
    if !garbage.is_empty() {
        rand::rngs::OsRng.fill_bytes(&mut garbage);
    }
    Ok(garbage)
}

fn build_terminator_and_version_flight(
    session: &mut Bip324Session,
    garbage: &[u8],
    send_initial_decoy: bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(GARBAGE_TERMINATOR_LEN + 64);
    out.extend_from_slice(&session.send_garbage_terminator);
    if send_initial_decoy {
        let mut decoy_bytes = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut decoy_bytes);
        // BIP 324: the very first packet after the garbage terminator authenticates `garbage`.
        let decoy_pkt = session
            .send
            .encrypt_packet(&decoy_bytes, garbage, true)
            .map_err(str::to_string)?;
        let version_pkt = session
            .send
            .encrypt_packet(&[], b"", false)
            .map_err(str::to_string)?;
        out.extend_from_slice(&decoy_pkt);
        out.extend_from_slice(&version_pkt);
    } else {
        let version_pkt = session
            .send
            .encrypt_packet(&[], garbage, false)
            .map_err(str::to_string)?;
        out.extend_from_slice(&version_pkt);
    }
    Ok(out)
}

async fn ensure_buffered_deadline(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    read_pos: usize,
    needed: usize,
    deadline: Instant,
) -> Result<(), String> {
    let mut chunk = [0u8; HANDSHAKE_READ_CHUNK_LEN];
    while read_buf.len() - read_pos < needed {
        let n = timeout_at(deadline, stream.read(&mut chunk))
            .await
            .map_err(|_| "BIP 324 handshake timed out".to_string())?
            .map_err(|err| err.to_string())?;
        if n == 0 {
            return Err("unexpected eof during BIP 324 handshake".to_string());
        }
        read_buf.extend_from_slice(&chunk[..n]);
    }
    Ok(())
}

async fn read_garbage_until_terminator(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    read_pos: &mut usize,
    terminator: &[u8; GARBAGE_TERMINATOR_LEN],
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let max_window = MAX_GARBAGE_LEN + GARBAGE_TERMINATOR_LEN;
    let mut scan_offset = 0usize;
    let mut chunk = [0u8; HANDSHAKE_READ_CHUNK_LEN];

    loop {
        let start = *read_pos;
        let avail = read_buf.len() - start;
        let inspect_len = avail.min(max_window);

        if inspect_len >= GARBAGE_TERMINATOR_LEN {
            let search_slice = &read_buf[start + scan_offset..start + inspect_len];
            if let Some(rel_idx) = search_slice
                .windows(GARBAGE_TERMINATOR_LEN)
                .position(|window| window == terminator)
            {
                let garbage_len = scan_offset + rel_idx;
                let garbage = read_buf[start..start + garbage_len].to_vec();
                *read_pos = start + garbage_len + GARBAGE_TERMINATOR_LEN;
                compact_read_buf_after_consume(read_buf, read_pos);
                return Ok(garbage);
            }
            scan_offset = inspect_len.saturating_sub(GARBAGE_TERMINATOR_LEN - 1);
        }

        if avail >= max_window {
            return Err(format!(
                "BIP 324 garbage exceeds MAX_GARBAGE_LEN ({MAX_GARBAGE_LEN}) without valid terminator"
            ));
        }

        let n = timeout_at(deadline, stream.read(&mut chunk))
            .await
            .map_err(|_| "BIP 324 handshake timed out waiting for garbage terminator".to_string())?
            .map_err(|err| err.to_string())?;
        if n == 0 {
            return Err("unexpected eof waiting for BIP 324 garbage terminator".to_string());
        }
        read_buf.extend_from_slice(&chunk[..n]);
    }
}

async fn read_and_authenticate_version_packet(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    read_pos: &mut usize,
    recv_cipher: &mut FsPacketCipher,
    peer_garbage: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    let mut first_packet = true;
    let mut decoys_seen = 0usize;

    loop {
        ensure_buffered_deadline(stream, read_buf, *read_pos, LENGTH_FIELD_LEN, deadline).await?;
        let start = *read_pos;
        let enc_len = [read_buf[start], read_buf[start + 1], read_buf[start + 2]];
        let payload_len = recv_cipher
            .peek_payload_len(enc_len)
            .map_err(str::to_string)?;
        if payload_len > MAX_HANDSHAKE_VERSION_PACKET_LEN {
            return Err(format!(
                "BIP 324 handshake packet length {payload_len} exceeds limit {MAX_HANDSHAKE_VERSION_PACKET_LEN}"
            ));
        }
        let frame_len = FsPacketCipher::packet_wire_len(payload_len)
            .ok_or_else(|| "BIP 324 handshake packet length overflow".to_string())?;
        ensure_buffered_deadline(stream, read_buf, *read_pos, frame_len, deadline).await?;

        let start = *read_pos;
        let aad = if first_packet { peer_garbage } else { b"" };
        let packet = recv_cipher
            .decrypt_packet(&read_buf[start..start + frame_len], aad)
            .map_err(str::to_string)?;
        *read_pos = start + frame_len;
        compact_read_buf_after_consume(read_buf, read_pos);
        first_packet = false;

        if packet.is_decoy {
            decoys_seen += 1;
            if decoys_seen > MAX_CONSECUTIVE_DECOYS {
                return Err("excessive consecutive BIP 324 decoy packets in handshake".to_string());
            }
            continue;
        }
        // Per BIP 324, unknown non-empty version packet payload bytes are ignored for future
        // transport extensions after AEAD authentication succeeds.
        return Ok(());
    }
}

fn compact_read_buf_after_consume(read_buf: &mut Vec<u8>, read_pos: &mut usize) {
    if *read_pos == read_buf.len() {
        read_buf.clear();
        *read_pos = 0;
        if read_buf.capacity() > READ_BUF_SHRINK_THRESHOLD {
            read_buf.shrink_to(READ_BUF_SHRINK_THRESHOLD);
        }
    } else if *read_pos >= READ_BUF_COMPACT_THRESHOLD && (*read_pos) * 2 >= read_buf.len() {
        read_buf.copy_within(*read_pos.., 0);
        read_buf.truncate(read_buf.len() - *read_pos);
        *read_pos = 0;
    }
}

fn reserve_read_buf(read_buf: &mut Vec<u8>, read_pos: &mut usize, reserve_step: usize) {
    let unread = read_buf.len() - *read_pos;
    if read_buf.capacity() - read_buf.len() < reserve_step {
        if *read_pos > 0 {
            read_buf.copy_within(*read_pos.., 0);
            read_buf.truncate(unread);
            *read_pos = 0;
        }
        read_buf.reserve(reserve_step);
    }
}

async fn read_v1_message(
    stream: &mut TcpStream,
    read_buf: &mut Vec<u8>,
    read_pos: &mut usize,
    magic: [u8; 4],
    max_payload: usize,
) -> Result<(String, Vec<u8>, usize), String> {
    loop {
        let unread = read_buf.len() - *read_pos;
        if unread >= 24 {
            let start = *read_pos;
            if read_buf[start..start + 4] != magic {
                return Err("invalid magic".to_string());
            }
            let cmd_end = read_buf[start + 4..start + 16]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(12);
            let cmd_bytes = &read_buf[start + 4..start + 4 + cmd_end];
            let length = u32::from_le_bytes([
                read_buf[start + 16],
                read_buf[start + 17],
                read_buf[start + 18],
                read_buf[start + 19],
            ]) as usize;
            let effective_cap = if cmd_bytes == b"block" {
                max_payload.min(MAX_BLOCK_PAYLOAD_SIZE)
            } else {
                max_payload
            };
            if length > effective_cap {
                return Err("payload too large".to_string());
            }
            let frame_len = 24usize
                .checked_add(length)
                .ok_or_else(|| "payload too large".to_string())?;
            if unread >= frame_len {
                let body_start = start + 24;
                let body_end = start + frame_len;
                let checksum = [
                    read_buf[start + 20],
                    read_buf[start + 21],
                    read_buf[start + 22],
                    read_buf[start + 23],
                ];
                let calc = sha256d(&read_buf[body_start..body_end]);
                if checksum != calc[..4] {
                    return Err("invalid payload checksum".to_string());
                }
                let command = cmd_bytes
                    .iter()
                    .map(|byte| *byte as char)
                    .collect::<String>();
                let payload = read_buf[body_start..body_end].to_vec();
                *read_pos = body_end;
                compact_read_buf_after_consume(read_buf, read_pos);
                return Ok((command, payload, frame_len));
            }

            // Grow incrementally by at most READ_BUF_CHUNK_RESERVE so a 24-byte header
            // alone cannot force a multi-megabyte allocation before bytes actually arrive.
            let needed = frame_len - unread;
            let reserve_step = needed.min(READ_BUF_CHUNK_RESERVE);
            reserve_read_buf(read_buf, read_pos, reserve_step);
        } else if read_buf.capacity() - read_buf.len() < 16 * 1024 {
            reserve_read_buf(read_buf, read_pos, READ_BUF_CHUNK_RESERVE);
        }

        let n = stream
            .read_buf(read_buf)
            .await
            .map_err(|err| err.to_string())?;
        if n == 0 {
            return Err("unexpected eof".to_string());
        }
    }
}

async fn read_v2_message(
    stream: &mut TcpStream,
    recv_cipher: &mut FsPacketCipher,
    read_buf: &mut Vec<u8>,
    read_pos: &mut usize,
    consecutive_decoys: &mut usize,
    max_payload: usize,
) -> Result<(String, Vec<u8>, usize), String> {
    let max_packet_contents = max_payload.saturating_add(13).min(MAX_PACKET_PAYLOAD_LEN);
    let mut total_wire_bytes = 0usize;

    loop {
        let unread = read_buf.len() - *read_pos;
        if unread >= LENGTH_FIELD_LEN {
            let start = *read_pos;
            let enc_len = [read_buf[start], read_buf[start + 1], read_buf[start + 2]];
            // Pure peek: does not advance cipher counters, preserving cancel-safety.
            let contents_len = recv_cipher
                .peek_payload_len(enc_len)
                .map_err(str::to_string)?;
            if contents_len > max_packet_contents {
                return Err("payload too large".to_string());
            }
            let frame_len = FsPacketCipher::packet_wire_len(contents_len)
                .ok_or_else(|| "payload too large".to_string())?;
            if unread >= frame_len {
                let decrypted = recv_cipher
                    .decrypt_packet(&read_buf[start..start + frame_len], b"")
                    .map_err(str::to_string)?;
                *read_pos = start + frame_len;
                compact_read_buf_after_consume(read_buf, read_pos);
                total_wire_bytes = total_wire_bytes.saturating_add(frame_len);

                if decrypted.is_decoy {
                    if decrypted.payload.len() > MAX_V2_DECOY_PAYLOAD_LEN {
                        return Err(format!(
                            "BIP 324 decoy packet exceeds maximum length ({} > {MAX_V2_DECOY_PAYLOAD_LEN})",
                            decrypted.payload.len()
                        ));
                    }
                    *consecutive_decoys = consecutive_decoys.saturating_add(1);
                    if *consecutive_decoys > MAX_CONSECUTIVE_DECOYS {
                        return Err(format!(
                            "excessive consecutive BIP 324 decoy packets (>{MAX_CONSECUTIVE_DECOYS})"
                        ));
                    }
                    continue;
                }

                *consecutive_decoys = 0;
                let (command, payload) = decode_v2_contents(&decrypted.payload)?;
                let effective_cap = if command == "block" {
                    max_payload.min(MAX_BLOCK_PAYLOAD_SIZE)
                } else {
                    max_payload
                };
                if payload.len() > effective_cap {
                    return Err("payload too large".to_string());
                }
                return Ok((command, payload, total_wire_bytes));
            }

            let needed = frame_len - unread;
            let reserve_step = needed.min(READ_BUF_CHUNK_RESERVE);
            reserve_read_buf(read_buf, read_pos, reserve_step);
        } else if read_buf.capacity() - read_buf.len() < 16 * 1024 {
            reserve_read_buf(read_buf, read_pos, READ_BUF_CHUNK_RESERVE);
        }

        let n = stream
            .read_buf(read_buf)
            .await
            .map_err(|err| err.to_string())?;
        if n == 0 {
            return Err("unexpected eof".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bip324::REKEY_INTERVAL;
    use tokio::net::TcpListener;

    const MAINNET_MAGIC: [u8; 4] = [0x24, 0xe9, 0x27, 0x64];
    const TESTNET_MAGIC: [u8; 4] = [0xfa, 0x1a, 0xf9, 0xbf];
    const REGTEST_MAGIC: [u8; 4] = [0xaa, 0xe8, 0x3f, 0x5f];

    #[test]
    fn short_id_framing_roundtrips_all_31_short_ids_and_long_fallback() {
        assert_eq!(SHORT_MESSAGE_IDS.len(), 31);
        for (idx, &cmd) in SHORT_MESSAGE_IDS.iter().enumerate() {
            let expected_id = (idx + 1) as u8;
            assert_eq!(command_to_short_id(cmd), Some(expected_id));
            assert_eq!(short_id_to_command(expected_id), Some(cmd));

            let body = vec![expected_id, 0xde, 0xad, 0xbe, 0xef];
            let encoded = encode_v2_contents(cmd, &body).expect("encode short");
            assert_eq!(encoded.len(), 1 + body.len());
            assert_eq!(encoded[0], expected_id);
            let (decoded_cmd, decoded_body) = decode_v2_contents(&encoded).expect("decode short");
            assert_eq!(decoded_cmd, cmd);
            assert_eq!(decoded_body, body);
        }

        // Long-encoding fallback for commands outside the short-ID table.
        for cmd in ["version", "verack", "getaddr", "sendheaders", "znbroadcast"] {
            assert_eq!(command_to_short_id(cmd), None);
            let body = b"flux-payload-bytes";
            let encoded = encode_v2_contents(cmd, body).expect("encode long");
            assert_eq!(encoded[0], 0x00);
            assert_eq!(encoded.len(), 13 + body.len());
            let (decoded_cmd, decoded_body) = decode_v2_contents(&encoded).expect("decode long");
            assert_eq!(decoded_cmd, cmd);
            assert_eq!(decoded_body, body);
        }

        // Error cases.
        assert!(decode_v2_contents(&[]).is_err());
        assert!(decode_v2_contents(&[0x00, b'v', b'e']).is_err());
        assert!(decode_v2_contents(&[0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(
            decode_v2_contents(&[0x00, b'v', 0, b'x', 0, 0, 0, 0, 0, 0, 0, 0, 0]).is_err(),
            "non-zero bytes after NUL padding must fail"
        );
        assert!(decode_v2_contents(&[250, 1, 2, 3]).is_err());
        assert!(encode_v2_contents("", &[]).is_err());
        assert!(encode_v2_contents("thirteenchars", &[]).is_err());
    }

    #[tokio::test]
    async fn v2_loopback_handshake_exchange_decoy_and_rekey_over_250_packets() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let init_cfg = V2HandshakeConfig {
            timeout: Duration::from_secs(5),
            garbage_len: Some(MAX_GARBAGE_LEN), // Exercise full 4095-byte max garbage!
            send_initial_decoy: true,
        };
        let resp_cfg = V2HandshakeConfig {
            timeout: Duration::from_secs(5),
            garbage_len: Some(333),
            send_initial_decoy: true,
        };

        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            P2pTransport::accept_with_config(sock, MAINNET_MAGIC, true, false, resp_cfg)
                .await
                .expect("responder handshake")
        });

        let client_sock = TcpStream::connect(addr).await.expect("connect");
        let mut init = P2pTransport::connect_v2_with_config(client_sock, MAINNET_MAGIC, init_cfg)
            .await
            .expect("initiator handshake");
        let mut resp = server_task.await.expect("join server");

        assert_eq!(init.protocol_version(), TransportVersion::V2);
        assert_eq!(resp.protocol_version(), TransportVersion::V2);
        assert_eq!(init.session_id(), resp.session_id());
        assert!(init.session_id().is_some());
        assert_eq!(init.session_id_prefix(), resp.session_id_prefix());

        // Exchange Flux P2P commands (both long-encoded and short-ID encoded) + interleaved decoys.
        for (cmd, payload) in [
            ("version", b"flux-version-170021".as_slice()),
            ("verack", b"".as_slice()),
            ("ping", &[1, 2, 3, 4, 5, 6, 7, 8]),
            ("pong", &[1, 2, 3, 4, 5, 6, 7, 8]),
            ("headers", &[0x01, 0xaa, 0xbb, 0xcc]),
            ("cmpheaders", &[0x02, 0x11, 0x22]),
            ("tx", &[0x04, 0x00, 0x00, 0x80]),
        ] {
            init.write_decoy(b"chaff-packet")
                .await
                .expect("write decoy");
            init.write_message(MAINNET_MAGIC, cmd, payload)
                .await
                .expect("write msg");
            let (got_cmd, got_payload) = resp
                .read_message(MAINNET_MAGIC, 4 * 1024 * 1024)
                .await
                .expect("read msg");
            assert_eq!(got_cmd, cmd);
            assert_eq!(got_payload, payload);
        }

        // Cross the forward-secret REKEY_INTERVAL (224) boundary in both directions (>250 packets).
        let packet_count = (REKEY_INTERVAL as usize) + 35;
        let resp_handle = tokio::spawn(async move {
            for seq in 0..packet_count {
                let (cmd, payload) = resp
                    .read_message(MAINNET_MAGIC, 1024 * 1024)
                    .await
                    .expect("resp read");
                assert_eq!(cmd, "ping");
                assert_eq!(payload, (seq as u64).to_le_bytes());
                resp.write_message(MAINNET_MAGIC, "pong", &(seq as u64).to_le_bytes())
                    .await
                    .expect("resp pong");
            }
            resp
        });

        for seq in 0..packet_count {
            init.write_message(MAINNET_MAGIC, "ping", &(seq as u64).to_le_bytes())
                .await
                .expect("init ping");
            let (cmd, payload) = init
                .read_message(MAINNET_MAGIC, 1024 * 1024)
                .await
                .expect("init read");
            assert_eq!(cmd, "pong");
            assert_eq!(payload, (seq as u64).to_le_bytes());
        }
        let resp = resp_handle.await.expect("join rekey task");
        let (init_send_epoch, init_recv_epoch) = init.v2_rekey_epochs().unwrap();
        let (resp_send_epoch, resp_recv_epoch) = resp.v2_rekey_epochs().unwrap();
        assert!(init_send_epoch >= 1);
        assert!(init_recv_epoch >= 1);
        assert_eq!(init_send_epoch, resp_recv_epoch);
        assert_eq!(resp_send_epoch, init_recv_epoch);
    }

    #[tokio::test]
    async fn v1_initiator_auto_detected_by_dual_responder_across_all_networks() {
        for magic in [MAINNET_MAGIC, TESTNET_MAGIC, REGTEST_MAGIC] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");

            let server_task = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.expect("accept");
                let mut transport =
                    P2pTransport::accept(sock, magic, true, false, Duration::from_secs(5))
                        .await
                        .expect("accept v1");
                assert_eq!(transport.protocol_version(), TransportVersion::V1);
                assert_eq!(transport.session_id(), None);
                let (cmd, payload) = transport
                    .read_message(magic, 64 * 1024)
                    .await
                    .expect("read v1 version");
                assert_eq!(cmd, "version");
                assert_eq!(payload, b"hello-v1");
                transport
                    .write_message(magic, "verack", &[])
                    .await
                    .expect("write v1 verack");
            });

            let client_sock = TcpStream::connect(addr).await.expect("connect");
            let mut v1_client = P2pTransport::from_v1(client_sock);
            v1_client
                .write_message(magic, "version", b"hello-v1")
                .await
                .expect("send v1 version");
            let (cmd, payload) = v1_client
                .read_message(magic, 64 * 1024)
                .await
                .expect("read v1 verack");
            assert_eq!(cmd, "verack");
            assert!(payload.is_empty());
            server_task.await.expect("server join");
        }

        // With v2_only = true, a v1 cleartext initiator must be rejected immediately.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let strict_server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            P2pTransport::accept(sock, MAINNET_MAGIC, true, true, Duration::from_secs(5)).await
        });
        let client_sock = TcpStream::connect(addr).await.expect("connect");
        let mut v1_client = P2pTransport::from_v1(client_sock);
        v1_client
            .write_message(MAINNET_MAGIC, "version", b"cleartext")
            .await
            .expect("send v1");
        let err = strict_server
            .await
            .expect("join")
            .err()
            .expect("v2_only must reject v1");
        assert!(err.contains("--v2-only"), "got: {err}");
    }

    #[tokio::test]
    async fn oversized_garbage_dos_and_wrong_terminator_are_rejected() {
        // 1. Oversized garbage (> MAX_GARBAGE_LEN = 4095) without terminator must be rejected.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            P2pTransport::accept(sock, MAINNET_MAGIC, true, false, Duration::from_secs(5)).await
        });

        let mut attacker = TcpStream::connect(addr).await.expect("connect");
        let fake_hs = Bip324Handshake::new(MAINNET_MAGIC, Role::Initiator).unwrap();
        let mut flood = Vec::with_capacity(PUBKEY_LEN + MAX_GARBAGE_LEN + 64);
        flood.extend_from_slice(&fake_hs.local_public_key());
        flood.resize(PUBKEY_LEN + MAX_GARBAGE_LEN + 64, 0xaa);
        attacker.write_all(&flood).await.expect("write flood");

        let err = server_task
            .await
            .expect("join")
            .err()
            .expect("oversized garbage must fail");
        assert!(
            err.contains("MAX_GARBAGE_LEN"),
            "expected MAX_GARBAGE_LEN rejection, got: {err}"
        );

        // 2. Tampered garbage byte causes AEAD failure on the first handshake packet even when
        //    the 16-byte garbage terminator itself is intact.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            P2pTransport::accept(sock, MAINNET_MAGIC, true, false, Duration::from_secs(5)).await
        });

        let mut client = TcpStream::connect(addr).await.expect("connect");
        let init_hs = Bip324Handshake::new(MAINNET_MAGIC, Role::Initiator).unwrap();
        let init_pk = init_hs.local_public_key();
        let original_garbage = vec![0x42u8; 32];
        let mut tampered_garbage = original_garbage.clone();
        tampered_garbage[7] ^= 0xff; // Flip a bit in the wire garbage!

        client.write_all(&init_pk).await.unwrap();
        client.write_all(&tampered_garbage).await.unwrap();
        let mut resp_pk = [0u8; PUBKEY_LEN];
        client.read_exact(&mut resp_pk).await.unwrap();
        let mut session = init_hs.complete(&resp_pk).unwrap();
        // Encrypt version packet authenticating `original_garbage` (mismatched with wire bytes).
        let tail = build_terminator_and_version_flight(&mut session, &original_garbage, false)
            .expect("flight3");
        client.write_all(&tail).await.unwrap();
        client.flush().await.unwrap();

        let err = server_task
            .await
            .expect("join")
            .err()
            .expect("tampered garbage must fail AEAD");
        assert!(err.contains("AEAD"), "expected AEAD error, got: {err}");
    }

    #[tokio::test]
    async fn excessive_decoys_and_tampered_ciphertext_are_rejected_and_read_is_cancel_safe() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            P2pTransport::accept(sock, MAINNET_MAGIC, true, false, Duration::from_secs(5))
                .await
                .expect("accept")
        });
        let client_sock = TcpStream::connect(addr).await.expect("connect");
        let mut init = P2pTransport::connect_v2(client_sock, MAINNET_MAGIC, Duration::from_secs(5))
            .await
            .expect("connect_v2");
        let mut resp = server_task.await.expect("join");

        // 1. Cancel-safety across partial encrypted packet arrival.
        let contents = encode_v2_contents("ping", &[9, 8, 7, 6, 5, 4, 3, 2]).unwrap();
        let raw_pkt = match &mut init {
            P2pTransport::V2 { cipher, .. } => cipher.send.encrypt_packet(&contents, b"", false),
            _ => unreachable!(),
        }
        .unwrap();
        if let P2pTransport::V2 { stream, .. } = &mut init {
            stream.write_all(&raw_pkt[..7]).await.unwrap();
        }
        let timed = timeout(
            Duration::from_millis(30),
            resp.read_message(MAINNET_MAGIC, 64 * 1024),
        )
        .await;
        assert!(timed.is_err(), "partial v2 packet must time out cleanly");
        if let P2pTransport::V2 { stream, .. } = &mut init {
            stream.write_all(&raw_pkt[7..]).await.unwrap();
        }
        let (cmd, payload) = resp
            .read_message(MAINNET_MAGIC, 64 * 1024)
            .await
            .expect("recover full v2 packet after cancellation");
        assert_eq!(cmd, "ping");
        assert_eq!(payload, vec![9, 8, 7, 6, 5, 4, 3, 2]);

        // 2. Sending MAX_CONSECUTIVE_DECOYS decoys followed by a real message succeeds and
        //    counts all decoy wire bytes in `read_message_counted`.
        for _ in 0..MAX_CONSECUTIVE_DECOYS {
            init.write_decoy(b"ok-decoy").await.unwrap();
        }
        init.write_message(MAINNET_MAGIC, "pong", &[1, 2, 3, 4])
            .await
            .unwrap();
        let (cmd, payload, wire_bytes) = resp
            .read_message_counted(MAINNET_MAGIC, 64 * 1024)
            .await
            .unwrap();
        assert_eq!(cmd, "pong");
        assert_eq!(payload, vec![1, 2, 3, 4]);
        assert!(
            wire_bytes > MAX_CONSECUTIVE_DECOYS * 20,
            "wire_bytes ({wire_bytes}) must include decoy packets"
        );

        // 2b. Oversized decoy packet (> MAX_V2_DECOY_PAYLOAD_LEN) is rejected immediately.
        let ov_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let ov_addr = ov_listener.local_addr().expect("addr");
        let ov_srv = tokio::spawn(async move {
            let (sock, _) = ov_listener.accept().await.expect("accept");
            P2pTransport::accept(sock, MAINNET_MAGIC, true, false, Duration::from_secs(5))
                .await
                .expect("accept")
        });
        let ov_sock = TcpStream::connect(ov_addr).await.expect("connect");
        let mut init_ov = P2pTransport::connect_v2(ov_sock, MAINNET_MAGIC, Duration::from_secs(5))
            .await
            .expect("connect_v2");
        let mut resp_ov = ov_srv.await.expect("join");
        init_ov
            .write_decoy(&vec![0xaa; MAX_V2_DECOY_PAYLOAD_LEN + 1])
            .await
            .unwrap();
        let ov_err = resp_ov
            .read_message(MAINNET_MAGIC, 64 * 1024)
            .await
            .expect_err("oversized decoy must be rejected");
        assert!(ov_err.contains("exceeds maximum length"), "got: {ov_err}");

        // 3. Sending MAX_CONSECUTIVE_DECOYS + 1 decoys triggers anti-DoS rejection.
        for _ in 0..=MAX_CONSECUTIVE_DECOYS {
            init.write_decoy(b"dos-decoy").await.unwrap();
        }
        let err = resp
            .read_message(MAINNET_MAGIC, 64 * 1024)
            .await
            .expect_err("excessive decoys must fail");
        assert!(err.contains("decoy"), "got: {err}");

        // 4. Tampered post-handshake ciphertext fails AEAD authentication immediately.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            P2pTransport::accept(sock, MAINNET_MAGIC, true, false, Duration::from_secs(5))
                .await
                .expect("accept")
        });
        let client_sock = TcpStream::connect(addr).await.expect("connect");
        let mut init = P2pTransport::connect_v2(client_sock, MAINNET_MAGIC, Duration::from_secs(5))
            .await
            .expect("connect_v2");
        let mut resp = server_task.await.expect("join");

        let contents = encode_v2_contents("tx", b"real-tx-bytes").unwrap();
        let mut pkt = match &mut init {
            P2pTransport::V2 { cipher, .. } => cipher.send.encrypt_packet(&contents, b"", false),
            _ => unreachable!(),
        }
        .unwrap();
        pkt[6] ^= 0x01; // Tamper with encrypted payload byte.
        if let P2pTransport::V2 { stream, .. } = &mut init {
            stream.write_all(&pkt).await.unwrap();
        }
        let err = resp
            .read_message(MAINNET_MAGIC, 64 * 1024)
            .await
            .expect_err("tampered ciphertext must fail");
        assert!(err.contains("AEAD"), "got: {err}");
    }

    #[tokio::test]
    async fn v2_initiator_fast_detects_v1_magic_and_rejects_post_terminator_downgrade() {
        // 1. V1 server immediately sending network magic triggers `V2HandshakeError::PeerIsV1`
        //    which is eligible for graceful v1 fallback.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (done1_tx, done1_rx) = tokio::sync::oneshot::channel::<()>();
        let v1_banner_server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let v1_frame = encode_v1_frame(MAINNET_MAGIC, "version", b"legacy-v1").unwrap();
            sock.write_all(&v1_frame).await.unwrap();
            sock.flush().await.unwrap();
            let _ = done1_rx.await;
        });
        let sock = TcpStream::connect(addr).await.expect("connect");
        let err = P2pTransport::connect_v2(sock, MAINNET_MAGIC, Duration::from_secs(5))
            .await
            .err()
            .expect("v1 magic response must not complete v2");
        assert_eq!(err, V2HandshakeError::PeerIsV1);
        assert!(err.allows_v1_fallback());
        let _ = done1_tx.send(());
        v1_banner_server.await.expect("join v1 banner server");

        // 2. Peer that completes ECDH + matches the 16-byte garbage terminator but sends a
        //    corrupted version AEAD tag returns `ProtocolViolation` (must NOT downgrade to v1!).
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (done2_tx, done2_rx) = tokio::sync::oneshot::channel::<()>();
        let mitm_server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut init_pk = [0u8; PUBKEY_LEN];
            sock.read_exact(&mut init_pk).await.unwrap();
            let resp_hs = Bip324Handshake::new(MAINNET_MAGIC, Role::Responder).unwrap();
            let resp_pk = resp_hs.local_public_key();
            let mut session = resp_hs.complete(&init_pk).unwrap();
            let mut tail =
                build_terminator_and_version_flight(&mut session, b"resp-garbage", false).unwrap();
            // Flip the final byte (inside the Poly1305 AEAD tag) AFTER the valid terminator.
            let last = tail.len() - 1;
            tail[last] ^= 0xff;
            sock.write_all(&resp_pk).await.unwrap();
            sock.write_all(b"resp-garbage").await.unwrap();
            sock.write_all(&tail).await.unwrap();
            sock.flush().await.unwrap();
            let _ = done2_rx.await;
        });
        let sock = TcpStream::connect(addr).await.expect("connect");
        let err = P2pTransport::connect_v2(sock, MAINNET_MAGIC, Duration::from_secs(5))
            .await
            .err()
            .expect("post-terminator AEAD tamper must fail");
        assert!(
            matches!(err, V2HandshakeError::ProtocolViolation(_)),
            "expected ProtocolViolation, got: {err:?}"
        );
        assert!(
            !err.allows_v1_fallback(),
            "post-terminator AEAD tampering must never silently downgrade to cleartext v1"
        );
        let _ = done2_tx.send(());
        mitm_server.await.expect("join mitm server");
    }
}
