//! Bounded, synchronous HTTP/1.x framing shared by the node and standalone CLI.
//! Sockets, TLS, redirects, authentication policy and deadlines belong to the caller.

use std::fmt;
use std::io::{self, BufRead, ErrorKind, Read};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use zeroize::Zeroizing;

pub(crate) fn rpc_post(
    path: &str,
    host: &str,
    body: &str,
    auth: Option<&(String, String)>,
) -> Zeroizing<String> {
    let mut request = Zeroizing::new(format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    ));
    if let Some((user, pass)) = auth {
        let credentials = Zeroizing::new(format!("{user}:{pass}"));
        let encoded = Zeroizing::new(BASE64_STANDARD.encode(credentials.as_bytes()));
        request.push_str("Authorization: Basic ");
        request.reserve(encoded.len() + 4 + body.len());
        request.push_str(&encoded);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(body);
    request
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ResponseLimits {
    pub status_line: usize,
    pub headers: usize,
    pub chunk_line: usize,
    pub body: usize,
    // The standalone CLI includes the empty line in its aggregate header budget.
    pub count_blank_line: bool,
    pub require_crlf: bool,
}

impl ResponseLimits {
    /// For a reply already capped as a whole, bound every field by that same cap.
    pub const fn uniform(limit: usize) -> Self {
        Self {
            status_line: limit,
            headers: limit,
            chunk_line: limit,
            body: limit,
            count_blank_line: true,
            require_crlf: true,
        }
    }
}

#[derive(Debug)]
pub(crate) enum ResponseError {
    // The RPC client must distinguish a lost reply after send from bad framing.
    Io(String),
    Protocol(&'static str),
    TooLarge {
        limit: usize,
        declared: Option<usize>,
    },
}

impl fmt::Display for ResponseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => f.write_str(msg),
            Self::Protocol(msg) => f.write_str(msg),
            Self::TooLarge {
                limit,
                declared: Some(len),
            } => {
                write!(
                    f,
                    "response Content-Length ({len}) exceeded maximum size of {limit} bytes"
                )
            }
            Self::TooLarge {
                limit,
                declared: None,
            } => {
                write!(f, "response exceeded maximum size of {limit} bytes")
            }
        }
    }
}

use ResponseError::{Io, Protocol, TooLarge};

pub(crate) fn trim_crlf(line: &[u8]) -> &[u8] {
    let without_lf = line.strip_suffix(b"\n").unwrap_or(line);
    without_lf.strip_suffix(b"\r").unwrap_or(without_lf)
}

// Stop before copying a line beyond its budget. Reuse the scratch buffer across
// headers and across chunks, including when the peer writes a byte at a time.
fn read_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    max: usize,
    label: &str,
    overflow: &'static str,
) -> Result<(), ResponseError> {
    line.clear();
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(Io(format!("I/O error while reading {label}: {err}"))),
        };
        if available.is_empty() {
            return Err(Io(format!("unexpected EOF while reading {label}")));
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let take = newline.map_or(available.len(), |i| i + 1);
        if take > max - line.len() {
            return Err(Protocol(overflow));
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(());
        }
    }
}

pub(crate) fn read_status(
    reader: &mut impl BufRead,
    max: usize,
    require_crlf: bool,
) -> Result<u16, ResponseError> {
    let mut line = Vec::new();
    read_line(
        reader,
        &mut line,
        max,
        "HTTP status line",
        "HTTP status line exceeded limit",
    )?;
    if require_crlf && !line.ends_with(b"\r\n") {
        return Err(Protocol("invalid HTTP status line"));
    }
    let text = std::str::from_utf8(trim_crlf(&line))
        .map_err(|_| Protocol("invalid UTF-8 in HTTP status line"))?;
    let mut parts = text.split_ascii_whitespace();
    let version = parts.next().ok_or(Protocol("empty HTTP status line"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(Protocol("invalid HTTP version in response status line"));
    }
    let code = parts.next().ok_or(Protocol("missing HTTP status code"))?;
    if code.len() != 3 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Protocol("invalid HTTP status code"));
    }
    code.parse()
        .map_err(|_| Protocol("invalid HTTP status code"))
}

#[derive(Debug)]
pub(crate) struct ResponseHead {
    limits: ResponseLimits,
    pub status_code: u16,
    content_length: Option<usize>,
    chunked: bool,
    unsupported_encoding: bool,
}

pub(crate) fn read_head(
    reader: &mut impl BufRead,
    limits: ResponseLimits,
) -> Result<ResponseHead, ResponseError> {
    let mut line = Vec::new();
    let mut head = ResponseHead {
        status_code: read_status(reader, limits.status_line, limits.require_crlf)?,
        limits,
        content_length: None,
        chunked: false,
        unsupported_encoding: false,
    };

    let mut remaining = limits.headers;
    const OVERFLOW: &str = "HTTP response headers exceeded size limit";
    loop {
        read_line(
            reader,
            &mut line,
            remaining.max(2).min(limits.headers),
            "HTTP response headers",
            OVERFLOW,
        )?;
        if limits.require_crlf && !line.ends_with(b"\r\n") {
            return Err(Protocol("malformed HTTP response header"));
        }
        let trimmed = trim_crlf(&line);
        if !trimmed.is_empty() || limits.count_blank_line {
            remaining = remaining
                .checked_sub(line.len())
                .ok_or(Protocol(OVERFLOW))?;
        }
        if trimmed.is_empty() {
            return Ok(head);
        }
        let header = std::str::from_utf8(trimmed)
            .map_err(|_| Protocol("invalid UTF-8 in HTTP response header"))?;
        let (name, value) = header
            .split_once(':')
            .ok_or(Protocol("malformed HTTP response header"))?;
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Protocol("invalid Content-Length header"));
            }
            let len = value
                .parse::<usize>()
                .map_err(|_| Protocol("invalid Content-Length header"))?;
            if head.content_length.is_some_and(|prev| prev != len) {
                return Err(Protocol(
                    "conflicting Content-Length headers in HTTP response",
                ));
            }
            head.content_length = Some(len);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            for token in value.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if token.eq_ignore_ascii_case("chunked") {
                    head.chunked = true;
                } else if !token.eq_ignore_ascii_case("identity") {
                    head.unsupported_encoding = true;
                }
            }
        }
    }
}

impl ResponseHead {
    pub(crate) fn read_body(self, reader: &mut impl BufRead) -> Result<Vec<u8>, ResponseError> {
        let limits = self.limits;
        if self.content_length.is_some_and(|len| len > limits.body) {
            return Err(TooLarge {
                limit: limits.body,
                declared: self.content_length,
            });
        }
        if self.unsupported_encoding {
            return Err(Protocol("unsupported Transfer-Encoding in HTTP response"));
        }
        if self.chunked {
            return read_chunked(reader, limits);
        }
        if let Some(len) = self.content_length {
            let mut body = Vec::new();
            append_exact(reader, &mut body, len).map_err(|err| {
                Io(format!(
                    "connection error while reading HTTP response body: {err}"
                ))
            })?;
            return Ok(body);
        }
        read_to_end_capped(reader, limits.body)
    }
}

// Grow only as bytes arrive, even if a short response declares a large length.
fn append_exact(reader: &mut impl Read, dst: &mut Vec<u8>, length: usize) -> io::Result<()> {
    let received = reader.take(length as u64).read_to_end(dst)?;
    if received != length {
        return Err(io::Error::new(
            ErrorKind::UnexpectedEof,
            "server closed connection before full HTTP body was received",
        ));
    }
    Ok(())
}

pub(crate) fn read_to_end_capped(
    reader: &mut impl Read,
    limit: usize,
) -> Result<Vec<u8>, ResponseError> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let take = (limit - out.len()).saturating_add(1).min(buf.len());
        match reader.read(&mut buf[..take]) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if n > limit - out.len() {
                    return Err(TooLarge {
                        limit,
                        declared: None,
                    });
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(Io(format!(
                    "connection error while reading HTTP response body: {err}"
                )))
            }
        }
    }
}

fn read_chunked(
    reader: &mut impl BufRead,
    limits: ResponseLimits,
) -> Result<Vec<u8>, ResponseError> {
    let mut body = Vec::new();
    let mut line = Vec::new();
    loop {
        read_line(
            reader,
            &mut line,
            limits.chunk_line,
            "chunked HTTP response",
            "HTTP chunk size header exceeded limit",
        )?;
        if !line.ends_with(b"\r\n") {
            return Err(Protocol("malformed HTTP chunk size header"));
        }
        let size_line = std::str::from_utf8(trim_crlf(&line))
            .map_err(|_| Protocol("invalid UTF-8 in HTTP chunk size"))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        if hex.is_empty() {
            return Err(Protocol("empty HTTP chunk size"));
        }
        let size =
            usize::from_str_radix(hex, 16).map_err(|_| Protocol("invalid HTTP chunk size"))?;
        if size == 0 {
            let mut remaining = limits.headers;
            loop {
                read_line(
                    reader,
                    &mut line,
                    remaining,
                    "HTTP chunk trailers",
                    "HTTP chunk trailers exceeded header limit",
                )?;
                remaining -= line.len();
                if line == b"\r\n" {
                    return Ok(body);
                }
                if !line.ends_with(b"\r\n") || !line.contains(&b':') {
                    return Err(Protocol("malformed HTTP chunk trailer"));
                }
            }
        }
        if size > limits.body - body.len() {
            return Err(TooLarge {
                limit: limits.body,
                declared: None,
            });
        }
        append_exact(reader, &mut body, size).map_err(|err| {
            Io(format!(
                "connection error while reading HTTP chunk data: {err}"
            ))
        })?;
        let mut delimiter = [0; 2];
        reader
            .read_exact(&mut delimiter)
            .map_err(|err| Io(format!("I/O error after HTTP chunk data: {err}")))?;
        if delimiter != *b"\r\n" {
            return Err(Protocol("malformed HTTP chunk delimiter"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    const LIMITS: ResponseLimits = ResponseLimits {
        status_line: 17,
        headers: 64,
        chunk_line: 12,
        body: 4,
        count_blank_line: true,
        require_crlf: true,
    };

    fn decode(mut wire: &[u8]) -> Result<Vec<u8>, ResponseError> {
        read_head(&mut wire, LIMITS)?.read_body(&mut wire)
    }

    #[test]
    fn fixed_and_close_delimited_bodies_are_capped_and_complete() {
        let mut reader =
            &b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\ncontent-length: 4\r\n\r\ndataextra"[..];
        let head = read_head(&mut reader, LIMITS).unwrap();
        assert_eq!(head.status_code, 200);
        assert_eq!(head.read_body(&mut reader).unwrap(), b"data");
        assert_eq!(reader, b"extra");
        assert_eq!(decode(b"HTTP/1.0 200 OK\r\n\r\ndata").unwrap(), b"data");
        assert!(matches!(
            decode(b"HTTP/1.1 200 OK\r\n\r\nextra"),
            Err(TooLarge { .. })
        ));
        assert!(matches!(
            decode(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n"),
            Err(TooLarge {
                declared: Some(5),
                ..
            })
        ));
        assert!(matches!(
            decode(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabc"),
            Err(Io(_))
        ));
        for headers in [
            "Content-Length: 2\r\nContent-Length: 3",
            "Content-Length: -1",
            "Transfer-Encoding: notchunked",
        ] {
            let wire = format!("HTTP/1.1 200 OK\r\n{headers}\r\n\r\n");
            assert!(matches!(decode(wire.as_bytes()), Err(Protocol(_))));
        }
    }

    #[test]
    fn exact_header_budget_depends_on_whether_blank_line_counts() {
        let wire = b"HTTP/1.1 200 OK\r\nA: b\r\nB: c\r\n\r\n";
        let mut limits = ResponseLimits {
            headers: 12,
            ..LIMITS
        };
        assert!(read_head(&mut &wire[..], limits).is_err());
        limits.count_blank_line = false;
        assert!(read_head(&mut &wire[..], limits).is_ok());
        limits.headers = 11;
        assert!(read_head(&mut &wire[..], limits).is_err());
        limits.headers = 14;
        limits.count_blank_line = true;
        assert!(read_head(&mut &wire[..], limits).is_ok());
        limits.status_line -= 1;
        assert!(read_head(&mut &wire[..], limits).is_err());
    }

    #[test]
    fn fragmented_chunks_consume_bounded_trailers_and_stop_exactly() {
        let wire = b"HTTP/1.1 200 OK\r\ntRaNsFeR-EnCoDiNg: ChUnKeD\r\n\r\n2;ext=1\r\nab\r\n2\r\ncd\r\n0\r\nX-Test: ok\r\n\r\nnext";
        let mut reader = BufReader::with_capacity(1, &wire[..]);
        let head = read_head(&mut reader, LIMITS).unwrap();
        assert_eq!(head.read_body(&mut reader).unwrap(), b"abcd");
        assert_eq!(reader.into_inner(), b"next");
    }

    #[test]
    fn truncated_chunks_remain_io_failures_and_invalid_framing_is_distinct() {
        let chunked = |data: &str| {
            let wire = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{data}");
            decode(wire.as_bytes())
        };
        for data in ["1\r\nx\r\n", "2\r\nx", "0\r\n", "0\r\nX: a\r\n"] {
            assert!(matches!(chunked(data), Err(Io(_))));
        }
        for data in ["z\r\n", "1\r\nx--", "1;longer=than-limit\r\n"] {
            assert!(matches!(chunked(data), Err(Protocol(_))));
        }
        assert!(matches!(chunked("3\r\nabc\r\n2\r\n"), Err(TooLarge { .. })));
        let trailers = format!("0\r\n{}\r\n", "X: x\r\n".repeat(11));
        assert!(matches!(chunked(&trailers), Err(Protocol(_))));
    }
}
