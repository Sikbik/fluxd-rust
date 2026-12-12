//! HTTP/1.x framing for single-request connections. Keep the head and body
//! reads separate so RPC can authenticate before accepting a request body.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::{timeout_at, Instant};

#[derive(Debug)]
pub(crate) enum HeadError {
    Empty,
    Incomplete,
    TooLarge,
    Timeout,
    Io(io::Error),
}

#[derive(Debug)]
pub(crate) enum BodyError {
    TooLarge,
    Truncated,
    Timeout,
    Io(io::Error),
}

pub(crate) struct RequestHead {
    buffer: Vec<u8>,
    pub body_start: usize,
}

/// The budget includes the entire CRLF CRLF delimiter. The only read-ahead is
/// what shares its final socket read, bounded by the caller's scratch slice.
pub(crate) async fn read_head(
    stream: &mut (impl AsyncRead + Unpin),
    deadline: Instant,
    max_bytes: usize,
    scratch: &mut [u8],
) -> Result<RequestHead, HeadError> {
    let mut buffer = Vec::with_capacity(1024);
    while buffer.len() < max_bytes {
        let n = timeout_at(deadline, stream.read(scratch))
            .await
            .map_err(|_| HeadError::Timeout)?
            .map_err(HeadError::Io)?;
        if n == 0 {
            return Err(if buffer.is_empty() {
                HeadError::Empty
            } else {
                HeadError::Incomplete
            });
        }
        // Only the last three old bytes can begin a newly complete delimiter.
        let start = buffer.len().saturating_sub(3);
        buffer.extend_from_slice(&scratch[..n]);
        if let Some(pos) = buffer[start..].windows(4).position(|w| w == b"\r\n\r\n") {
            let body_start = start + pos + 4;
            if body_start > max_bytes {
                return Err(HeadError::TooLarge);
            }
            return Ok(RequestHead { buffer, body_start });
        }
    }
    Err(HeadError::TooLarge)
}

impl RequestHead {
    pub(crate) fn headers(&self) -> &[u8] {
        &self.buffer[..self.body_start - 4]
    }

    pub(crate) fn buffered_body(&self) -> &[u8] {
        &self.buffer[self.body_start..]
    }

    pub(crate) async fn read_body(
        &self,
        stream: &mut (impl AsyncRead + Unpin),
        deadline: Instant,
        length: usize,
        max_bytes: usize,
        scratch: &mut [u8],
    ) -> Result<Vec<u8>, BodyError> {
        if length > max_bytes {
            return Err(BodyError::TooLarge);
        }
        let initial = self.buffered_body();
        let mut body = initial[..initial.len().min(length)].to_vec();
        while body.len() < length {
            let take = (length - body.len()).min(scratch.len());
            let n = timeout_at(deadline, stream.read(&mut scratch[..take]))
                .await
                .map_err(|_| BodyError::Timeout)?
                .map_err(BodyError::Io)?;
            if n == 0 {
                return Err(BodyError::Truncated);
            }
            body.extend_from_slice(&scratch[..n]);
        }
        Ok(body)
    }
}

pub(crate) fn request_line(line: &str) -> (&str, &str, Option<&str>) {
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or("/");
    match target.split_once('?') {
        Some((path, query)) => (method, path, Some(query)),
        None => (method, target, None),
    }
}

pub(crate) fn response<'a>(
    status: &str,
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    body: &str,
) -> Vec<u8> {
    let mut response = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in headers {
        response.push_str(name);
        response.push_str(": ");
        response.push_str(value);
        response.push_str("\r\n");
    }
    response.push_str("Content-Length: ");
    response.push_str(&body.len().to_string());
    response.push_str("\r\nConnection: close\r\n\r\n");
    response.push_str(body);
    response.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn header_budget_includes_split_delimiter_but_not_buffered_payload() {
        let wire = b"POST /rpc?a=b HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc";
        let limit = wire.len() - 3;
        let deadline = Instant::now() + Duration::from_secs(1);
        for size in [1, 2, 3, limit - 1, limit, limit + 1, wire.len()] {
            let mut scratch = vec![0; size];
            let mut reader = &wire[..];
            let head = read_head(&mut reader, deadline, limit, &mut scratch)
                .await
                .unwrap();
            assert_eq!(head.headers(), &wire[..limit - 4]);
            assert_eq!(head.buffered_body().len() + reader.len(), 3);
            assert_eq!(
                head.read_body(&mut reader, deadline, 3, 3, &mut scratch)
                    .await
                    .unwrap(),
                b"abc"
            );
            assert!(matches!(
                read_head(&mut &wire[..], deadline, limit - 1, &mut scratch).await,
                Err(HeadError::TooLarge)
            ));
        }
        assert_eq!(
            request_line("POST /rpc?a=b HTTP/1.1"),
            ("POST", "/rpc", Some("a=b"))
        );
    }

    #[tokio::test]
    async fn head_and_body_report_empty_partial_and_over_limit_separately() {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut scratch = [0; 32];
        assert!(matches!(
            read_head(&mut &b""[..], deadline, 32, &mut scratch).await,
            Err(HeadError::Empty)
        ));
        assert!(matches!(
            read_head(&mut &b"GET /"[..], deadline, 32, &mut scratch).await,
            Err(HeadError::Incomplete)
        ));
        let mut reader = &b"POST / HTTP/1.1\r\n\r\nab"[..];
        let head = read_head(&mut reader, deadline, 32, &mut scratch)
            .await
            .unwrap();
        assert_eq!(head.buffered_body(), b"ab");
        assert!(matches!(
            head.read_body(&mut reader, deadline, usize::MAX, 3, &mut scratch)
                .await,
            Err(BodyError::TooLarge)
        ));
        assert!(matches!(
            head.read_body(&mut reader, deadline, 3, 3, &mut scratch)
                .await,
            Err(BodyError::Truncated)
        ));
        assert_eq!(
            head.read_body(&mut reader, deadline, 1, 3, &mut scratch)
                .await
                .unwrap(),
            b"a"
        );
    }

    #[test]
    fn responses_preserve_custom_headers_and_count_utf8_bytes() {
        let wire = response("429 Too Many Requests", [("Retry-After", "1")], "é");
        assert_eq!(wire, "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 2\r\nConnection: close\r\n\r\né".as_bytes());
    }
}
