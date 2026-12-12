//! Pure-Rust RFC 1928 / RFC 1929 SOCKS5 client for proxied P2P and Fusion connections.
//!
//! Hostname connections always use `ATYP=0x03` so `.onion` v3 and DNS names
//! resolve exclusively inside Tor / the SOCKS5 proxy with zero local DNS leaks.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Mutex, OnceLock};

use fluxd_log::log_warn;
use rand::RngCore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{timeout_at, Duration, Instant};
use zeroize::Zeroizing;

/// RFC 1929 stream isolation enforcement mode during SOCKS5 method negotiation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamIsolationMode {
    /// Used only by non-Tor liveness probes that accept no-auth (`0x00`).
    Disabled,
    /// Generic `--proxy`: offer no-auth + RFC 1929 (`0x02`), logging a warning on no-auth fallback.
    PreferRfc1929WithWarning,
    /// `--tor` privacy mode: require RFC 1929 username/password (`0x02`) and fail closed if the
    /// server selects no-auth (`0x00`) or rejects `0x02`.
    RequireRfc1929,
}

fn warn_no_auth_fallback_once(proxy: SocketAddr) {
    static WARNED: OnceLock<Mutex<HashSet<SocketAddr>>> = OnceLock::new();
    let set = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        if guard.insert(proxy) {
            log_warn!(
                "SOCKS5 proxy {proxy} selected no-auth (0x00) instead of RFC 1929 username/password (0x02); per-connection stream isolation is disabled under --proxy"
            );
        }
    }
}

const SOCKS5_VERSION: u8 = 0x05;
const AUTH_NO_AUTH: u8 = 0x00;
const AUTH_USER_PASS: u8 = 0x02;
const AUTH_NO_ACCEPTABLE: u8 = 0xff;
const RFC1929_VERSION: u8 = 0x01;
const CMD_CONNECT: u8 = 0x01;
const RSV_ZERO: u8 = 0x00;

const ATYP_IPV4: u8 = 0x01;
const ATYP_DOMAIN: u8 = 0x03;
const ATYP_IPV6: u8 = 0x04;

/// Standard local Tor SOCKS5 ports: system Tor daemon (`9050`) and Tor Browser (`9150`).
pub const DEFAULT_TOR_SOCKS_PORTS: [u16; 2] = [9050, 9150];

fn reply_code_description(rep: u8) -> &'static str {
    match rep {
        0x00 => "succeeded",
        0x01 => "general SOCKS server failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown SOCKS5 error",
    }
}

impl StreamIsolationMode {
    fn greeting(self) -> &'static [u8] {
        match self {
            Self::RequireRfc1929 => &[SOCKS5_VERSION, 1, AUTH_USER_PASS],
            Self::PreferRfc1929WithWarning => &[SOCKS5_VERSION, 2, AUTH_NO_AUTH, AUTH_USER_PASS],
            Self::Disabled => &[SOCKS5_VERSION, 1, AUTH_NO_AUTH],
        }
    }
}

type AuthRequest = Zeroizing<[u8; 35]>;

fn isolation_credentials() -> AuthRequest {
    // Fresh independent 64-bit username and password, each encoded as 16 hex digits.
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut entropy = Zeroizing::new([0u8; 16]);
    rand::rngs::OsRng.fill_bytes(&mut *entropy);
    let mut req = Zeroizing::new([0u8; 35]);
    req[0] = RFC1929_VERSION;
    req[1] = 16;
    req[18] = 16;
    for (i, &byte) in entropy.iter().enumerate() {
        let offset = 2 + 2 * i + usize::from(i >= 8);
        req[offset] = HEX[(byte >> 4) as usize];
        req[offset + 1] = HEX[(byte & 0x0f) as usize];
    }
    req
}

fn auth_request(
    proxy: SocketAddr,
    isolation: StreamIsolationMode,
    resp: [u8; 2],
) -> Result<Option<AuthRequest>, String> {
    if resp[0] != SOCKS5_VERSION {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned invalid protocol version 0x{:02x}",
            resp[0]
        ));
    }
    match resp[1] {
        AUTH_NO_AUTH => match isolation {
            StreamIsolationMode::RequireRfc1929 => Err(format!(
                "SOCKS5 proxy {proxy} selected no-auth (0x00) instead of RFC 1929 username/password (0x02); refusing to disable Tor stream isolation"
            )),
            StreamIsolationMode::PreferRfc1929WithWarning => {
                warn_no_auth_fallback_once(proxy);
                Ok(None)
            }
            StreamIsolationMode::Disabled => Ok(None),
        },
        AUTH_USER_PASS
            if matches!(
                isolation,
                StreamIsolationMode::RequireRfc1929 | StreamIsolationMode::PreferRfc1929WithWarning
            ) =>
        {
            Ok(Some(isolation_credentials()))
        }
        AUTH_NO_ACCEPTABLE => {
            if isolation == StreamIsolationMode::RequireRfc1929 {
                Err(format!(
                    "SOCKS5 proxy {proxy} rejected RFC 1929 username/password auth (0x02) required for Tor stream isolation"
                ))
            } else {
                Err(format!(
                    "SOCKS5 proxy {proxy} rejected offered authentication methods"
                ))
            }
        }
        other => Err(format!(
            "SOCKS5 proxy {proxy} selected unsupported auth method 0x{other:02x}"
        )),
    }
}

fn check_auth_reply(proxy: SocketAddr, auth_resp: [u8; 2]) -> Result<(), String> {
    if auth_resp[0] != RFC1929_VERSION {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned invalid RFC 1929 auth version 0x{:02x}",
            auth_resp[0]
        ));
    }
    if auth_resp[1] != 0x00 {
        return Err(format!(
            "SOCKS5 proxy {proxy} rejected RFC 1929 stream-isolation auth (status 0x{:02x})",
            auth_resp[1]
        ));
    }
    Ok(())
}

/// Return the number of BND.ADDR + BND.PORT bytes to drain, or None for a
/// domain whose length byte must be read next. Do not consume application data.
fn bind_len(
    proxy: SocketAddr,
    target_desc: &str,
    header: [u8; 4],
) -> Result<Option<usize>, String> {
    if header[0] != SOCKS5_VERSION {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned invalid reply version 0x{:02x}",
            header[0]
        ));
    }
    if header[2] != RSV_ZERO {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned non-zero RSV byte 0x{:02x} in reply",
            header[2]
        ));
    }
    let rep = header[1];
    if rep != 0x00 {
        return Err(format!(
            "SOCKS5 proxy {proxy} rejected connect to {target_desc}: {} (code 0x{rep:02x})",
            reply_code_description(rep)
        ));
    }

    match header[3] {
        ATYP_IPV4 => Ok(Some(4 + 2)),
        ATYP_IPV6 => Ok(Some(16 + 2)),
        ATYP_DOMAIN => Ok(None),
        other => Err(format!(
            "SOCKS5 proxy {proxy} returned invalid reply address type 0x{other:02x}"
        )),
    }
}

fn domain_bind_len(proxy: SocketAddr, len: u8) -> Result<usize, String> {
    if len == 0 {
        return Err(format!(
            "SOCKS5 proxy {proxy} returned empty domain in ATYP=0x03 reply"
        ));
    }
    Ok(usize::from(len) + 2)
}

/// Both transports send the same ATYP=0x03 request. The destination is never
/// passed to an OS resolver, including when it is an onion service.
fn host_request(host: &str, port: u16) -> Result<Vec<u8>, String> {
    if host.is_empty() {
        return Err("SOCKS5 target hostname must not be empty".to_string());
    }
    if host.len() > 255 {
        return Err(format!(
            "SOCKS5 target hostname length {} exceeds RFC 1928 maximum of 255 bytes",
            host.len()
        ));
    }
    if !host.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("SOCKS5 target hostname must be printable ASCII".to_string());
    }

    let mut req = Vec::with_capacity(7 + host.len());
    req.extend_from_slice(&[
        SOCKS5_VERSION,
        CMD_CONNECT,
        RSV_ZERO,
        ATYP_DOMAIN,
        host.len() as u8,
    ]);
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    Ok(req)
}

async fn perform_greeting(
    stream: &mut TcpStream,
    proxy: SocketAddr,
    isolation: StreamIsolationMode,
) -> Result<(), String> {
    let mut reply = [0u8; 2];
    stream
        .write_all(isolation.greeting())
        .await
        .map_err(|err| format!("SOCKS5 proxy {proxy} greeting write failed: {err}"))?;
    stream
        .read_exact(&mut reply)
        .await
        .map_err(|err| format!("SOCKS5 proxy {proxy} greeting read failed: {err}"))?;
    if let Some(auth) = auth_request(proxy, isolation, reply)? {
        stream
            .write_all(&auth[..])
            .await
            .map_err(|err| format!("SOCKS5 proxy {proxy} RFC 1929 auth write failed: {err}"))?;
        stream
            .read_exact(&mut reply)
            .await
            .map_err(|err| format!("SOCKS5 proxy {proxy} RFC 1929 auth read failed: {err}"))?;
        check_auth_reply(proxy, reply)?;
    }
    Ok(())
}

fn perform_greeting_blocking(
    stream: &mut (impl Read + Write),
    proxy: SocketAddr,
    isolation: StreamIsolationMode,
) -> Result<(), String> {
    let mut reply = [0u8; 2];
    stream
        .write_all(isolation.greeting())
        .map_err(|err| format!("SOCKS5 proxy {proxy} greeting write failed: {err}"))?;
    stream
        .read_exact(&mut reply)
        .map_err(|err| format!("SOCKS5 proxy {proxy} greeting read failed: {err}"))?;
    if let Some(auth) = auth_request(proxy, isolation, reply)? {
        stream
            .write_all(&auth[..])
            .map_err(|err| format!("SOCKS5 proxy {proxy} RFC 1929 auth write failed: {err}"))?;
        stream
            .read_exact(&mut reply)
            .map_err(|err| format!("SOCKS5 proxy {proxy} RFC 1929 auth read failed: {err}"))?;
        check_auth_reply(proxy, reply)?;
    }
    Ok(())
}

/// Negotiate on the caller's deadline-enforcing stream. Only the caller opens
/// the proxy socket, so its deadline also covers the subsequent TLS exchange.
pub fn connect_host_blocking(
    stream: &mut (impl Read + Write),
    proxy: SocketAddr,
    host: &str,
    port: u16,
    isolation: StreamIsolationMode,
) -> Result<(), String> {
    let req = host_request(host, port)?;
    perform_greeting_blocking(stream, proxy, isolation)?;
    stream
        .write_all(&req)
        .map_err(|err| format!("SOCKS5 CONNECT write failed: {err}"))?;
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .map_err(|err| format!("SOCKS5 CONNECT reply read failed: {err}"))?;
    let len = match bind_len(proxy, &format!("{host}:{port}"), header)? {
        Some(len) => len,
        None => {
            let mut byte = [0u8; 1];
            stream
                .read_exact(&mut byte)
                .map_err(|err| format!("SOCKS5 domain bind len read failed: {err}"))?;
            domain_bind_len(proxy, byte[0])?
        }
    };
    let mut drain = [0u8; 257];
    stream
        .read_exact(&mut drain[..len])
        .map_err(|err| format!("SOCKS5 proxy {proxy} reply bind address read failed: {err}"))
}

/// Blocking no-auth liveness check for the setup wizard and CLI doctor.
pub fn probe_socks5_blocking(proxy: SocketAddr, timeout: Duration) -> bool {
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&proxy, timeout) else {
        return false;
    };
    if stream.set_read_timeout(Some(timeout)).is_err()
        || stream.set_write_timeout(Some(timeout)).is_err()
    {
        return false;
    }
    perform_greeting_blocking(&mut stream, proxy, StreamIsolationMode::Disabled).is_ok()
}

async fn connect(
    proxy: SocketAddr,
    timeout: Duration,
    isolation: StreamIsolationMode,
    target_desc: &str,
    request: &[u8],
) -> Result<TcpStream, String> {
    let deadline = Instant::now() + timeout;
    let fut = async {
        let mut stream = TcpStream::connect(proxy)
            .await
            .map_err(|err| format!("failed to connect to SOCKS5 proxy {proxy}: {err}"))?;
        let _ = stream.set_nodelay(true);
        perform_greeting(&mut stream, proxy, isolation).await?;
        stream.write_all(request).await.map_err(|err| {
            format!("SOCKS5 proxy {proxy} CONNECT write failed for {target_desc}: {err}")
        })?;
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.map_err(|err| {
            format!("SOCKS5 proxy {proxy} reply read failed for {target_desc}: {err}")
        })?;
        let len = match bind_len(proxy, target_desc, header)? {
            Some(len) => len,
            None => {
                let mut byte = [0u8; 1];
                stream.read_exact(&mut byte).await.map_err(|err| {
                    format!("SOCKS5 proxy {proxy} reply domain length read failed: {err}")
                })?;
                domain_bind_len(proxy, byte[0])?
            }
        };
        let mut drain = [0u8; 257];
        stream
            .read_exact(&mut drain[..len])
            .await
            .map_err(|err| format!("SOCKS5 proxy {proxy} reply bind address read failed: {err}"))?;
        Ok(stream)
    };
    timeout_at(deadline, fut)
        .await
        .map_err(|_| format!("SOCKS5 connect via {proxy} to {target_desc} timed out"))?
}

/// Connects to an IPv4 or IPv6 `target` through an RFC 1928 SOCKS5 proxy using generic proxy
/// stream-isolation preference (prefers RFC 1929 and warns on no-auth fallback).
#[cfg(test)]
pub async fn connect_via_socks5_addr(
    proxy: SocketAddr,
    target: SocketAddr,
    timeout: Duration,
) -> Result<TcpStream, String> {
    connect_via_socks5_addr_with_isolation(
        proxy,
        target,
        timeout,
        StreamIsolationMode::PreferRfc1929WithWarning,
    )
    .await
}

/// Connects to an IPv4 or IPv6 `target` through an RFC 1928 SOCKS5 proxy with explicit
/// RFC 1929 stream isolation enforcement.
pub async fn connect_via_socks5_addr_with_isolation(
    proxy: SocketAddr,
    target: SocketAddr,
    timeout: Duration,
    isolation: StreamIsolationMode,
) -> Result<TcpStream, String> {
    let mut req = [0u8; 22];
    req[0] = SOCKS5_VERSION;
    req[1] = CMD_CONNECT;
    req[2] = RSV_ZERO;
    let req_len = match target.ip() {
        IpAddr::V4(ip4) => {
            req[3] = ATYP_IPV4;
            req[4..8].copy_from_slice(&ip4.octets());
            req[8..10].copy_from_slice(&target.port().to_be_bytes());
            10
        }
        IpAddr::V6(ip6) => {
            req[3] = ATYP_IPV6;
            req[4..20].copy_from_slice(&ip6.octets());
            req[20..22].copy_from_slice(&target.port().to_be_bytes());
            22
        }
    };

    connect(
        proxy,
        timeout,
        isolation,
        &target.to_string(),
        &req[..req_len],
    )
    .await
}

/// Connects to a hostname or `.onion` v3 service through an RFC 1928 SOCKS5 proxy
/// using `ATYP=0x03` so resolution happens solely inside Tor / the proxy (zero local DNS leak).
#[cfg(test)]
pub async fn connect_via_socks5_host(
    proxy: SocketAddr,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, String> {
    connect_via_socks5_host_with_isolation(
        proxy,
        host,
        port,
        timeout,
        StreamIsolationMode::PreferRfc1929WithWarning,
    )
    .await
}

/// Connects to a hostname or `.onion` v3 service through an RFC 1928 SOCKS5 proxy using
/// `ATYP=0x03` with explicit RFC 1929 stream isolation enforcement.
pub async fn connect_via_socks5_host_with_isolation(
    proxy: SocketAddr,
    host: &str,
    port: u16,
    timeout: Duration,
    isolation: StreamIsolationMode,
) -> Result<TcpStream, String> {
    let request = host_request(host, port)?;
    connect(
        proxy,
        timeout,
        isolation,
        &format!("{host}:{port}"),
        &request,
    )
    .await
}

/// Probes whether a reachable RFC 1928 SOCKS5 proxy accepting no-auth is listening at `proxy`.
pub async fn probe_socks5_proxy(proxy: SocketAddr, timeout: Duration) -> bool {
    probe(proxy, timeout, StreamIsolationMode::Disabled).await
}

/// Probes whether a Tor SOCKS5 proxy supporting RFC 1929 stream isolation is listening at `proxy`.
pub async fn probe_tor_socks5_proxy(proxy: SocketAddr, timeout: Duration) -> bool {
    probe(proxy, timeout, StreamIsolationMode::RequireRfc1929).await
}

async fn probe(proxy: SocketAddr, timeout: Duration, isolation: StreamIsolationMode) -> bool {
    let deadline = Instant::now() + timeout;
    let fut = async {
        let mut stream = TcpStream::connect(proxy).await.ok()?;
        let _ = stream.set_nodelay(true);
        perform_greeting(&mut stream, proxy, isolation).await.ok()?;
        Some(())
    };
    matches!(timeout_at(deadline, fut).await, Ok(Some(())))
}

/// Auto-detects a locally running Tor SOCKS5 proxy on `127.0.0.1:9050` then `127.0.0.1:9150`.
pub async fn detect_tor_proxy(timeout: Duration) -> Option<SocketAddr> {
    for port in DEFAULT_TOR_SOCKS_PORTS {
        let candidate = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        if probe_tor_socks5_proxy(candidate, timeout).await {
            return Some(candidate);
        }
    }
    None
}

/// Returns a concise OS-aware installation hint for running Tor with `fluxd-rust`.
pub fn tor_install_hint() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Tor SOCKS5 proxy not detected on 127.0.0.1:9050 or 127.0.0.1:9150.\n\
         Install & start Tor:\n\
         \x20 macOS:         brew install tor && brew services start tor\n\
         \x20 Arch/Omarchy:  sudo pacman -S tor && sudo systemctl enable --now tor\n\
         \x20 Debian/Ubuntu: sudo apt install tor\n\
         Or pass a custom proxy: --proxy 127.0.0.1:9050"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Tor SOCKS5 proxy not detected on 127.0.0.1:9050 or 127.0.0.1:9150.\n\
         Install & start Tor:\n\
         \x20 Arch/Omarchy:  sudo pacman -S tor && sudo systemctl enable --now tor\n\
         \x20 Debian/Ubuntu: sudo apt install tor\n\
         \x20 macOS:         brew install tor && brew services start tor\n\
         Or pass a custom proxy: --proxy 127.0.0.1:9050"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;
    use tokio::net::TcpListener;

    #[test]
    fn blocking_connect_keeps_remote_dns_isolation_and_exact_bind_boundary() {
        struct MockSocket {
            replies: &'static [u8],
            sent: Vec<u8>,
        }
        impl Read for MockSocket {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                Read::read(&mut self.replies, buf)
            }
        }
        impl Write for MockSocket {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Write::write(&mut self.sent, buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let proxy = SocketAddr::from(([127, 0, 0, 1], 9050));
        let mut previous = None;
        for _ in 0..2 {
            let mut socket = MockSocket {
                replies: b"\x05\x02\x01\x00\x05\x00\x00\x03\x03abc\x23\x5aTLS",
                sent: Vec::new(),
            };
            connect_host_blocking(
                &mut socket,
                proxy,
                "example.invalid",
                443,
                StreamIsolationMode::RequireRfc1929,
            )
            .unwrap();
            assert_eq!(&socket.sent[..3], &[5, 1, 2]);
            let auth = &socket.sent[3..38];
            assert_eq!(&auth[..2], &[1, 16]);
            assert_eq!(auth[18], 16);
            assert!(auth[2..18]
                .iter()
                .chain(&auth[19..])
                .all(u8::is_ascii_hexdigit));
            assert_ne!(previous.as_deref(), Some(auth));
            previous = Some(auth.to_vec());
            assert_eq!(
                &socket.sent[38..],
                b"\x05\x01\x00\x03\x0fexample.invalid\x01\xbb"
            );
            assert_eq!(socket.replies, b"TLS");
        }
    }

    #[derive(Debug, Eq, PartialEq)]
    enum CapturedTarget {
        Ipv4([u8; 4], u16),
        Ipv6([u8; 16], u16),
        Domain(String, u16),
    }

    async fn spawn_mock_socks5_server(
        reply_code: u8,
        bnd_atyp: u8,
        echo_banner: Option<&'static [u8]>,
    ) -> (
        SocketAddr,
        tokio::task::JoinHandle<Result<CapturedTarget, String>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.map_err(|e| e.to_string())?;
            let mut greeting = [0u8; 4];
            sock.read_exact(&mut greeting)
                .await
                .map_err(|e| e.to_string())?;
            if greeting != [0x05, 0x02, 0x00, 0x02] {
                return Err(format!("unexpected greeting: {greeting:?}"));
            }
            sock.write_all(&[0x05, 0x00])
                .await
                .map_err(|e| e.to_string())?;

            let mut req_hdr = [0u8; 4];
            sock.read_exact(&mut req_hdr)
                .await
                .map_err(|e| e.to_string())?;
            if req_hdr[0] != 0x05 || req_hdr[1] != 0x01 || req_hdr[2] != 0x00 {
                return Err(format!("unexpected CONNECT header: {req_hdr:?}"));
            }

            let captured = match req_hdr[3] {
                ATYP_IPV4 => {
                    let mut ip = [0u8; 4];
                    let mut port = [0u8; 2];
                    sock.read_exact(&mut ip).await.map_err(|e| e.to_string())?;
                    sock.read_exact(&mut port)
                        .await
                        .map_err(|e| e.to_string())?;
                    CapturedTarget::Ipv4(ip, u16::from_be_bytes(port))
                }
                ATYP_IPV6 => {
                    let mut ip = [0u8; 16];
                    let mut port = [0u8; 2];
                    sock.read_exact(&mut ip).await.map_err(|e| e.to_string())?;
                    sock.read_exact(&mut port)
                        .await
                        .map_err(|e| e.to_string())?;
                    CapturedTarget::Ipv6(ip, u16::from_be_bytes(port))
                }
                ATYP_DOMAIN => {
                    let mut len = [0u8; 1];
                    sock.read_exact(&mut len).await.map_err(|e| e.to_string())?;
                    let mut host = vec![0u8; usize::from(len[0])];
                    sock.read_exact(&mut host)
                        .await
                        .map_err(|e| e.to_string())?;
                    let mut port = [0u8; 2];
                    sock.read_exact(&mut port)
                        .await
                        .map_err(|e| e.to_string())?;
                    let host_str = String::from_utf8(host).map_err(|e| e.to_string())?;
                    CapturedTarget::Domain(host_str, u16::from_be_bytes(port))
                }
                other => return Err(format!("unexpected atyp 0x{other:02x}")),
            };

            let mut reply = vec![0x05, reply_code, 0x00, bnd_atyp];
            match bnd_atyp {
                ATYP_IPV4 => {
                    reply.extend_from_slice(&[127, 0, 0, 1]);
                    reply.extend_from_slice(&9050u16.to_be_bytes());
                }
                ATYP_IPV6 => {
                    reply.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
                    reply.extend_from_slice(&9050u16.to_be_bytes());
                }
                ATYP_DOMAIN => {
                    let bnd = b"tor-exit.local";
                    reply.push(bnd.len() as u8);
                    reply.extend_from_slice(bnd);
                    reply.extend_from_slice(&9050u16.to_be_bytes());
                }
                _ => unreachable!(),
            }
            sock.write_all(&reply).await.map_err(|e| e.to_string())?;

            if reply_code == 0x00 {
                if let Some(banner) = echo_banner {
                    sock.write_all(banner).await.map_err(|e| e.to_string())?;
                }
            }
            Ok(captured)
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn socks5_connect_ipv4_roundtrip() {
        let (proxy, srv) = spawn_mock_socks5_server(0x00, ATYP_IPV4, Some(b"FLUX-V4")).await;
        let target: SocketAddr = "45.33.32.156:16125".parse().expect("ipv4 target");

        let mut stream = connect_via_socks5_addr(proxy, target, Duration::from_secs(2))
            .await
            .expect("socks5 ipv4 connect");
        let mut buf = [0u8; 7];
        stream.read_exact(&mut buf).await.expect("read banner");
        assert_eq!(&buf, b"FLUX-V4");

        let captured = srv.await.expect("join").expect("server ok");
        assert_eq!(captured, CapturedTarget::Ipv4([45, 33, 32, 156], 16125));
    }

    #[tokio::test]
    async fn socks5_connect_ipv6_and_ipv6_bnd_addr() {
        let (proxy, srv) = spawn_mock_socks5_server(0x00, ATYP_IPV6, Some(b"FLUX-V6")).await;
        let ip6: Ipv6Addr = "2606:4700:4700::1111".parse().expect("ipv6");
        let target = SocketAddr::new(IpAddr::V6(ip6), 16125);

        let mut stream = connect_via_socks5_addr(proxy, target, Duration::from_secs(2))
            .await
            .expect("socks5 ipv6 connect");
        let mut buf = [0u8; 7];
        stream.read_exact(&mut buf).await.expect("read banner");
        assert_eq!(&buf, b"FLUX-V6");

        let captured = srv.await.expect("join").expect("server ok");
        assert_eq!(captured, CapturedTarget::Ipv6(ip6.octets(), 16125));
    }

    #[tokio::test]
    async fn socks5_connect_onion_v3_domain_and_validation() {
        let onion = format!("{}.onion", "a".repeat(56));
        let (proxy, srv) = spawn_mock_socks5_server(0x00, ATYP_DOMAIN, Some(b"ONION-OK")).await;

        let mut stream = connect_via_socks5_host(proxy, &onion, 16125, Duration::from_secs(2))
            .await
            .expect("socks5 onion connect");
        let mut buf = [0u8; 8];
        stream.read_exact(&mut buf).await.expect("read banner");
        assert_eq!(&buf, b"ONION-OK");

        let captured = srv.await.expect("join").expect("server ok");
        assert_eq!(captured, CapturedTarget::Domain(onion, 16125));

        // Empty and >255-byte hostnames must be rejected locally without contacting the proxy.
        let dummy_proxy: SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(
            connect_via_socks5_host(dummy_proxy, "", 16125, Duration::from_millis(50))
                .await
                .is_err()
        );
        let too_long = "a".repeat(256);
        assert!(
            connect_via_socks5_host(dummy_proxy, &too_long, 16125, Duration::from_millis(50))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn socks5_reports_rfc1928_failure_codes() {
        let (proxy, srv) = spawn_mock_socks5_server(0x05, ATYP_IPV4, None).await;
        let target: SocketAddr = "1.1.1.1:16125".parse().unwrap();
        let err = connect_via_socks5_addr(proxy, target, Duration::from_secs(2))
            .await
            .expect_err("expected REP=0x05 failure");
        assert!(
            err.contains("connection refused") && err.contains("0x05"),
            "unexpected error: {err}"
        );
        let _ = srv.await;

        let (proxy2, srv2) = spawn_mock_socks5_server(0x04, ATYP_IPV4, None).await;
        let err2 = connect_via_socks5_host(
            proxy2,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.onion",
            16125,
            Duration::from_secs(2),
        )
        .await
        .expect_err("expected REP=0x04 failure");
        assert!(
            err2.contains("host unreachable") && err2.contains("0x04"),
            "unexpected error: {err2}"
        );
        let _ = srv2.await;
    }

    #[tokio::test]
    async fn probe_socks5_proxy_distinguishes_valid_and_invalid_endpoints() {
        // Valid SOCKS5 server.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let good_addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 3];
            sock.read_exact(&mut buf).await.expect("read");
            assert_eq!(buf, [0x05, 0x01, 0x00]);
            sock.write_all(&[0x05, 0x00]).await.expect("write");
        });
        assert!(probe_socks5_proxy(good_addr, Duration::from_secs(2)).await);
        server.await.expect("join");

        // Non-SOCKS5 HTTP server must return false.
        let bad_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let bad_addr = bad_listener.local_addr().expect("addr");
        let bad_server = tokio::spawn(async move {
            let (mut sock, _) = bad_listener.accept().await.expect("accept");
            let mut buf = [0u8; 3];
            let _ = sock.read_exact(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        });
        assert!(!probe_socks5_proxy(bad_addr, Duration::from_secs(2)).await);
        bad_server.await.expect("join");

        // Auth-requiring SOCKS5 server (`0x05, 0xff`) must return false.
        let auth_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let auth_addr = auth_listener.local_addr().expect("addr");
        let auth_server = tokio::spawn(async move {
            let (mut sock, _) = auth_listener.accept().await.expect("accept");
            let mut buf = [0u8; 3];
            let _ = sock.read_exact(&mut buf).await;
            let _ = sock.write_all(&[0x05, 0xff]).await;
        });
        assert!(!probe_socks5_proxy(auth_addr, Duration::from_secs(2)).await);
        auth_server.await.expect("join");
    }

    #[tokio::test]
    async fn socks5_rfc1929_stream_isolation_auth_and_randomization() {
        async fn run_isolated_roundtrip(
            auth_reply: [u8; 2],
        ) -> (
            Result<TcpStream, String>,
            tokio::task::JoinHandle<Result<(String, String), String>>,
        ) {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let proxy = listener.local_addr().expect("addr");
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.map_err(|e| e.to_string())?;
                let mut greeting = [0u8; 4];
                sock.read_exact(&mut greeting)
                    .await
                    .map_err(|e| e.to_string())?;
                if greeting != [0x05, 0x02, 0x00, 0x02] {
                    return Err(format!("unexpected greeting: {greeting:?}"));
                }
                // Select RFC 1929 username/password stream isolation.
                sock.write_all(&[0x05, 0x02])
                    .await
                    .map_err(|e| e.to_string())?;

                let mut auth_hdr = [0u8; 2];
                sock.read_exact(&mut auth_hdr)
                    .await
                    .map_err(|e| e.to_string())?;
                if auth_hdr[0] != 0x01 || auth_hdr[1] != 16 {
                    return Err(format!("unexpected RFC 1929 user header: {auth_hdr:?}"));
                }
                let mut user = [0u8; 16];
                sock.read_exact(&mut user)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut plen = [0u8; 1];
                sock.read_exact(&mut plen)
                    .await
                    .map_err(|e| e.to_string())?;
                if plen[0] != 16 {
                    return Err(format!("unexpected RFC 1929 pass len: {}", plen[0]));
                }
                let mut pass = [0u8; 16];
                sock.read_exact(&mut pass)
                    .await
                    .map_err(|e| e.to_string())?;

                sock.write_all(&auth_reply)
                    .await
                    .map_err(|e| e.to_string())?;

                if auth_reply == [0x01, 0x00] {
                    let mut req = [0u8; 10];
                    sock.read_exact(&mut req).await.map_err(|e| e.to_string())?;
                    sock.write_all(&[0x05, 0x00, 0x00, ATYP_IPV4, 127, 0, 0, 1, 0x23, 0x5a])
                        .await
                        .map_err(|e| e.to_string())?;
                    sock.write_all(b"ISOLATED")
                        .await
                        .map_err(|e| e.to_string())?;
                }

                let u = String::from_utf8(user.to_vec()).map_err(|e| e.to_string())?;
                let p = String::from_utf8(pass.to_vec()).map_err(|e| e.to_string())?;
                Ok((u, p))
            });

            let target: SocketAddr = "45.33.32.156:16125".parse().unwrap();
            let res = connect_via_socks5_addr(proxy, target, Duration::from_secs(2)).await;
            (res, srv)
        }

        let (res1, srv1) = run_isolated_roundtrip([0x01, 0x00]).await;
        let mut s1 = res1.expect("first isolated connection succeeds");
        let mut banner = [0u8; 8];
        s1.read_exact(&mut banner).await.expect("banner");
        assert_eq!(&banner, b"ISOLATED");
        let (u1, p1) = srv1.await.expect("join1").expect("srv1 ok");
        assert_eq!(u1.len(), 16);
        assert_eq!(p1.len(), 16);
        assert!(u1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(p1.bytes().all(|b| b.is_ascii_hexdigit()));

        let (res2, srv2) = run_isolated_roundtrip([0x01, 0x00]).await;
        let _s2 = res2.expect("second isolated connection succeeds");
        let (u2, p2) = srv2.await.expect("join2").expect("srv2 ok");
        assert_ne!(
            (u1, p1),
            (u2, p2),
            "per-connection RFC 1929 credentials must be freshly randomized"
        );

        // Non-zero RFC 1929 status must fail cleanly.
        let (res_fail, srv_fail) = run_isolated_roundtrip([0x01, 0x01]).await;
        let err = res_fail.expect_err("RFC 1929 status 0x01 must fail");
        assert!(
            err.contains("RFC 1929") && err.contains("0x01"),
            "unexpected error: {err}"
        );
        let _ = srv_fail.await;
    }

    #[tokio::test]
    async fn socks5_rejects_nonzero_rsv_and_zero_length_domain_replies() {
        // 1. Non-zero RSV byte in reply header must be rejected per RFC 1928 section 6.
        let rsv_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let rsv_proxy = rsv_listener.local_addr().expect("addr");
        let rsv_srv = tokio::spawn(async move {
            let (mut sock, _) = rsv_listener.accept().await.expect("accept");
            let mut greeting = [0u8; 4];
            sock.read_exact(&mut greeting).await.expect("greeting");
            sock.write_all(&[0x05, 0x00]).await.expect("auth");
            let mut req = [0u8; 10];
            sock.read_exact(&mut req).await.expect("req");
            // RSV = 0x01 (non-zero, invalid per RFC 1928 §6).
            sock.write_all(&[0x05, 0x00, 0x01, ATYP_IPV4, 127, 0, 0, 1, 0x23, 0x5a])
                .await
                .expect("reply");
        });
        let target: SocketAddr = "1.1.1.1:16125".parse().unwrap();
        let err = connect_via_socks5_addr(rsv_proxy, target, Duration::from_secs(2))
            .await
            .expect_err("non-zero RSV must be rejected");
        assert!(err.contains("RSV"), "unexpected error: {err}");
        rsv_srv.await.expect("join rsv");

        // 2. Zero-length domain in ATYP=0x03 reply must be rejected per RFC 1928 section 6.
        let dom_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let dom_proxy = dom_listener.local_addr().expect("addr");
        let dom_srv = tokio::spawn(async move {
            let (mut sock, _) = dom_listener.accept().await.expect("accept");
            let mut greeting = [0u8; 4];
            sock.read_exact(&mut greeting).await.expect("greeting");
            sock.write_all(&[0x05, 0x00]).await.expect("auth");
            let mut req = [0u8; 10];
            sock.read_exact(&mut req).await.expect("req");
            // ATYP_DOMAIN with length = 0 followed by 2-byte port.
            sock.write_all(&[0x05, 0x00, 0x00, ATYP_DOMAIN, 0x00, 0x23, 0x5a])
                .await
                .expect("reply");
        });
        let err2 = connect_via_socks5_addr(dom_proxy, target, Duration::from_secs(2))
            .await
            .expect_err("0-length ATYP=0x03 domain must be rejected");
        assert!(
            err2.contains("empty domain") && err2.contains("ATYP=0x03"),
            "unexpected error: {err2}"
        );
        dom_srv.await.expect("join dom");
    }

    #[test]
    fn tor_install_hint_mentions_supported_platforms_and_custom_proxy() {
        let hint = tor_install_hint();
        assert!(hint.contains("sudo pacman -S tor && sudo systemctl enable --now tor"));
        assert!(hint.contains("sudo apt install tor"));
        assert!(hint.contains("brew install tor && brew services start tor"));
        assert!(hint.contains("--proxy 127.0.0.1:9050"));
        assert_eq!(DEFAULT_TOR_SOCKS_PORTS, [9050, 9150]);
    }

    #[tokio::test]
    async fn socks5_tor_mode_requires_rfc1929_and_refuses_no_auth_fallback() {
        // 1. Server offering NO_AUTH (0x00) is refused in RequireRfc1929 (--tor) mode.
        let listener_no_auth = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_no_auth = listener_no_auth.local_addr().expect("addr");
        let srv_no_auth = tokio::spawn(async move {
            let (mut sock, _) = listener_no_auth.accept().await.expect("accept");
            let mut greeting = [0u8; 3];
            sock.read_exact(&mut greeting).await.expect("greeting");
            // In RequireRfc1929 mode, client offers ONLY method 0x02 (never 0x00).
            assert_eq!(greeting, [0x05, 0x01, AUTH_USER_PASS]);
            // Misbehaving server ignores offer and replies NO_AUTH (0x00).
            sock.write_all(&[0x05, AUTH_NO_AUTH]).await.expect("reply");
        });
        let target: SocketAddr = "45.33.32.156:16125".parse().unwrap();
        let err = connect_via_socks5_addr_with_isolation(
            proxy_no_auth,
            target,
            Duration::from_secs(2),
            StreamIsolationMode::RequireRfc1929,
        )
        .await
        .expect_err("Tor mode must refuse NO_AUTH fallback");
        assert!(
            err.contains("RFC 1929") && err.contains("stream isolation"),
            "unexpected error: {err}"
        );
        srv_no_auth.await.expect("join no_auth");

        // 2. Server replying 0xFF (no acceptable methods) is refused in RequireRfc1929 mode.
        let listener_ff = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_ff = listener_ff.local_addr().expect("addr");
        let srv_ff = tokio::spawn(async move {
            let (mut sock, _) = listener_ff.accept().await.expect("accept");
            let mut greeting = [0u8; 3];
            sock.read_exact(&mut greeting).await.expect("greeting");
            assert_eq!(greeting, [0x05, 0x01, AUTH_USER_PASS]);
            sock.write_all(&[0x05, 0xff]).await.expect("reply");
        });
        let err_ff = connect_via_socks5_host_with_isolation(
            proxy_ff,
            "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion",
            16125,
            Duration::from_secs(2),
            StreamIsolationMode::RequireRfc1929,
        )
        .await
        .expect_err("Tor mode must fail when server rejects RFC 1929");
        assert!(err_ff.contains("RFC 1929"), "unexpected error: {err_ff}");
        srv_ff.await.expect("join ff");

        // 3. Server accepting RFC 1929 (0x02) succeeds in RequireRfc1929 mode and probe_tor_socks5_proxy.
        let listener_ok = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let proxy_ok = listener_ok.local_addr().expect("addr");
        let srv_ok = tokio::spawn(async move {
            for i in 0..2 {
                let (mut sock, _) = listener_ok.accept().await.expect("accept");
                let mut greeting = [0u8; 3];
                sock.read_exact(&mut greeting).await.expect("greeting");
                assert_eq!(greeting, [0x05, 0x01, AUTH_USER_PASS]);
                sock.write_all(&[0x05, AUTH_USER_PASS])
                    .await
                    .expect("select 0x02");
                let mut auth_hdr = [0u8; 2];
                sock.read_exact(&mut auth_hdr).await.expect("auth hdr");
                let mut user = vec![0u8; auth_hdr[1] as usize];
                sock.read_exact(&mut user).await.expect("user");
                let mut plen = [0u8; 1];
                sock.read_exact(&mut plen).await.expect("plen");
                let mut pass = vec![0u8; plen[0] as usize];
                sock.read_exact(&mut pass).await.expect("pass");
                sock.write_all(&[0x01, 0x00]).await.expect("auth ok");
                if i == 1 {
                    let mut req = [0u8; 10];
                    sock.read_exact(&mut req).await.expect("connect req");
                    sock.write_all(&[0x05, 0x00, 0x00, ATYP_IPV4, 127, 0, 0, 1, 0x23, 0x5a])
                        .await
                        .expect("connect ok");
                }
            }
        });
        assert!(probe_tor_socks5_proxy(proxy_ok, Duration::from_secs(2)).await);
        let _stream = connect_via_socks5_addr_with_isolation(
            proxy_ok,
            target,
            Duration::from_secs(2),
            StreamIsolationMode::RequireRfc1929,
        )
        .await
        .expect("RFC 1929 succeeds in Tor mode");
        srv_ok.await.expect("join ok");
    }
}
