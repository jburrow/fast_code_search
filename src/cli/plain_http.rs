//! Lightweight stdlib HTTP/1.1 GET client for plain `http://` servers.
//!
//! `fcs` is a short-lived CLI process whose normal target is a local
//! `http://127.0.0.1:8080` server. Building a `reqwest::blocking::Client`
//! spins up a Tokio runtime and parses the OS CA certificate bundle on every
//! invocation (~5-10 ms, longer than most searches). This module handles plain
//! `http://` GET requests directly over `std::net::TcpStream` with zero async
//! runtime or TLS setup, returning [`PlainGetOutcome::Fallback`] so callers
//! transparently fall back to `reqwest` for `https://`, proxies, redirects,
//! compressed bodies, or unusual URLs. The fallback client loads the CA
//! certificates as before: a plain `http://` server may redirect to
//! `https://` (an authenticating proxy in front of it, for example).

use anyhow::{anyhow, Result};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// Result of a direct plain-HTTP GET attempt.
pub(crate) enum PlainGetOutcome {
    /// Completed HTTP response (status may be 2xx, 4xx, 5xx, etc.; 3xx returns
    /// [`Self::Fallback`]).
    Response {
        status: u16,
        retry_after: Option<u64>,
        body: String,
    },
    /// Server could not be reached (connect failure or connect timeout).
    Unreachable(String),
    /// Connected to server, but reading/writing the response timed out.
    TimedOut(String),
    /// Request failed after connecting (or invalid bearer token).
    Failed(anyhow::Error),
    /// Not eligible for the fast path — caller should use `reqwest`.
    Fallback,
}

/// Returns `true` if `server` uses the plain `http://` scheme.
pub(crate) fn is_plain_http(server: &str) -> bool {
    server.len() >= 7 && server[..7].eq_ignore_ascii_case("http://")
}

/// Returns `true` if any HTTP/ALL proxy environment variable is set and non-empty.
fn has_proxy_env() -> bool {
    ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
        .iter()
        .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

struct ParsedHttpServer<'a> {
    authority: &'a str,
    host: &'a str,
    port: u16,
    base_path: &'a str,
}

fn parse_http_server(server: &str) -> Option<ParsedHttpServer<'_>> {
    if !is_plain_http(server) {
        return None;
    }
    let rest = &server[7..];
    if rest.is_empty() || rest.contains(['?', '#', '@', '\r', '\n', ' ', '\t']) {
        return None;
    }
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let host = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if tail.is_empty() {
            80
        } else {
            tail.strip_prefix(':')?.parse::<u16>().ok()?
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return None;
        }
        (h, p.parse::<u16>().ok()?)
    } else {
        (authority, 80)
    };
    // An international name needs IDNA (punycode) encoding: leave it to
    // reqwest.
    if host.is_empty() || !host.is_ascii() {
        return None;
    }
    Some(ParsedHttpServer {
        authority,
        host,
        port,
        base_path,
    })
}

fn append_percent_encoded(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
        }
    }
}

fn connect_server(
    host: &str,
    port: u16,
    timeout: Duration,
) -> std::result::Result<TcpStream, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        let addr = SocketAddr::new(ip, port);
        return TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string());
    }
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .collect();
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e.to_string()),
        }
    }
    Err(last_err.unwrap_or_else(|| format!("could not resolve {host}:{port}")))
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(anyhow!("unexpected EOF in chunked response"));
        }
        let size_str = line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| anyhow!("invalid chunk size {size_str:?}"))?;
        if size == 0 {
            // Drain trailing headers/CRLF.
            loop {
                line.clear();
                let m = reader.read_line(&mut line)?;
                if m == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
            }
            return Ok(out);
        }
        // The size comes from the server: grow the buffer as bytes arrive
        // rather than allocating whatever it declares up front.
        let got = (&mut *reader).take(size as u64).read_to_end(&mut out)?;
        if got != size {
            return Err(anyhow!("unexpected EOF in chunked response"));
        }
        line.clear();
        reader.read_line(&mut line)?;
    }
}

/// A socket whose reads and writes share one deadline, like reqwest's
/// whole-request timeout: each call gets only the time that is left, so a
/// server that trickles bytes cannot hold the request past `deadline`.
struct DeadlineStream {
    inner: TcpStream,
    deadline: Instant,
}

impl DeadlineStream {
    fn remaining(&self) -> std::io::Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "request timed out",
            ));
        }
        Ok(left)
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.inner.set_read_timeout(Some(left))?;
        self.inner.read(buf)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let left = self.remaining()?;
        self.inner.set_write_timeout(Some(left))?;
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Issue a single plain `http://` GET request to `{server}{path}` with `params`.
pub(crate) fn get(
    server: &str,
    path: &str,
    params: &[(&str, String)],
    token_env: &str,
    connect_timeout: Duration,
    total_timeout: Duration,
) -> PlainGetOutcome {
    let deadline = Instant::now() + total_timeout;
    if has_proxy_env() {
        return PlainGetOutcome::Fallback;
    }
    let Some(parsed) = parse_http_server(server) else {
        return PlainGetOutcome::Fallback;
    };
    if !path.starts_with('/') || path.contains(['\r', '\n', ' ']) {
        return PlainGetOutcome::Fallback;
    }

    let token = match std::env::var(token_env)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
    {
        Some(t) => {
            // Same header-value validation as `http_client`.
            if reqwest::header::HeaderValue::from_str(&format!("Bearer {t}")).is_err() {
                return PlainGetOutcome::Failed(anyhow!(
                    "${token_env} holds characters a header cannot carry"
                ));
            }
            Some(t)
        }
        None => None,
    };

    let mut req = String::with_capacity(256);
    req.push_str("GET ");
    req.push_str(parsed.base_path);
    req.push_str(path);
    if !params.is_empty() {
        let mut sep = if path.contains('?') { '&' } else { '?' };
        for (k, v) in params {
            req.push(sep);
            sep = '&';
            append_percent_encoded(&mut req, k);
            req.push('=');
            append_percent_encoded(&mut req, v);
        }
    }
    req.push_str(" HTTP/1.1\r\nHost: ");
    req.push_str(parsed.authority);
    req.push_str("\r\nConnection: close\r\nAccept: application/json\r\n");
    if let Some(t) = &token {
        req.push_str("Authorization: Bearer ");
        req.push_str(t);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    let connect_timeout = connect_timeout
        .min(total_timeout)
        .max(Duration::from_millis(1));
    let stream = match connect_server(parsed.host, parsed.port, connect_timeout) {
        Ok(s) => s,
        Err(e) => return PlainGetOutcome::Unreachable(e),
    };
    let _ = stream.set_nodelay(true);
    let mut stream = DeadlineStream {
        inner: stream,
        deadline,
    };

    if let Err(e) = stream.write_all(req.as_bytes()) {
        if is_timeout(&e) {
            return PlainGetOutcome::TimedOut(e.to_string());
        }
        return PlainGetOutcome::Failed(anyhow!("request failed: {e}"));
    }

    let mut reader = BufReader::with_capacity(8192, stream);
    let mut status_line = String::new();
    match reader.read_line(&mut status_line) {
        Ok(0) => return PlainGetOutcome::Failed(anyhow!("empty HTTP response")),
        Ok(_) => {}
        Err(e) if is_timeout(&e) => return PlainGetOutcome::TimedOut(e.to_string()),
        Err(e) => return PlainGetOutcome::Failed(anyhow!("request failed: {e}")),
    }

    let mut parts = status_line.split_whitespace();
    let Some(proto) = parts.next() else {
        return PlainGetOutcome::Fallback;
    };
    if !proto.starts_with("HTTP/1.") {
        return PlainGetOutcome::Fallback;
    }
    let Some(status) = parts.next().and_then(|s| s.parse::<u16>().ok()) else {
        return PlainGetOutcome::Fallback;
    };

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut retry_after: Option<u64> = None;
    let mut header_line = String::new();
    loop {
        header_line.clear();
        match reader.read_line(&mut header_line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) if is_timeout(&e) => return PlainGetOutcome::TimedOut(e.to_string()),
            Err(e) => return PlainGetOutcome::Failed(anyhow!("reading response: {e}")),
        }
        let trimmed = header_line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = value.parse::<usize>() {
                    content_length = Some(len);
                }
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                if value.eq_ignore_ascii_case("chunked") {
                    chunked = true;
                } else {
                    return PlainGetOutcome::Fallback;
                }
            } else if name.eq_ignore_ascii_case("content-encoding") {
                if !value.is_empty() && !value.eq_ignore_ascii_case("identity") {
                    return PlainGetOutcome::Fallback;
                }
            } else if name.eq_ignore_ascii_case("retry-after") {
                retry_after = value.parse::<u64>().ok();
            }
        }
    }

    if status < 200 || (300..400).contains(&status) {
        return PlainGetOutcome::Fallback;
    }

    let raw_body = if chunked {
        match read_chunked_body(&mut reader) {
            Ok(b) => b,
            Err(e) => return PlainGetOutcome::Failed(anyhow!("reading response: {e}")),
        }
    } else if let Some(len) = content_length {
        let mut buf = Vec::with_capacity(len.min(64 * 1024));
        if let Err(e) = reader.take(len as u64).read_to_end(&mut buf) {
            return PlainGetOutcome::Failed(anyhow!("reading response: {e}"));
        }
        if buf.len() != len {
            return PlainGetOutcome::Failed(anyhow!(
                "reading response: unexpected EOF ({} of {len} bytes)",
                buf.len()
            ));
        }
        buf
    } else {
        let mut buf = Vec::new();
        if let Err(e) = reader.read_to_end(&mut buf) {
            return PlainGetOutcome::Failed(anyhow!("reading response: {e}"));
        }
        buf
    };

    let body = String::from_utf8(raw_body)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    PlainGetOutcome::Response {
        status,
        retry_after,
        body,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn serve_once(response: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(response);
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn parses_plain_http_servers() {
        let p = parse_http_server("http://127.0.0.1:8080").unwrap();
        assert_eq!(
            (p.authority, p.host, p.port, p.base_path),
            ("127.0.0.1:8080", "127.0.0.1", 8080, "")
        );

        let p = parse_http_server("http://[::1]:8093/prefix/").unwrap();
        assert_eq!(
            (p.authority, p.host, p.port, p.base_path),
            ("[::1]:8093", "::1", 8093, "/prefix")
        );

        let p = parse_http_server("HTTP://localhost").unwrap();
        assert_eq!((p.host, p.port, p.base_path), ("localhost", 80, ""));

        assert!(parse_http_server("https://127.0.0.1:8080").is_none());
        assert!(parse_http_server("http://user:pass@127.0.0.1:8080").is_none());
        assert!(parse_http_server("http://bücher.example:8080").is_none());
    }

    #[test]
    fn percent_encodes_query_values() {
        let mut out = String::new();
        append_percent_encoded(&mut out, "fn\\s+\\w+\\( a+b");
        assert_eq!(out, "fn%5Cs%2B%5Cw%2B%5C%28%20a%2Bb");
    }

    #[test]
    fn decodes_chunked_body() {
        let raw = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        let mut cur = std::io::Cursor::new(&raw[..]);
        let decoded = read_chunked_body(&mut cur).unwrap();
        assert_eq!(decoded, b"Wikipedia");
    }

    #[test]
    fn huge_declared_chunk_fails_without_allocating_it() {
        // 0xffffffffffff bytes declared, 5 sent: an error, not an abort.
        let srv = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffff\r\nhello",
        );
        match get(
            &srv,
            "/api/search",
            &[],
            "FCS_TEST_UNUSED_TOKEN",
            Duration::from_secs(2),
            Duration::from_secs(2),
        ) {
            PlainGetOutcome::Failed(e) => assert!(e.to_string().contains("EOF"), "{e}"),
            _ => panic!("expected Failed"),
        }
    }

    #[test]
    fn trickling_server_hits_the_whole_request_deadline() {
        // One header byte every 100 ms: each read is quick, but the request
        // as a whole must stop at the 500 ms total.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
                for _ in 0..100 {
                    std::thread::sleep(Duration::from_millis(100));
                    if stream.write_all(b"X").is_err() {
                        break;
                    }
                }
            }
        });
        let start = Instant::now();
        let outcome = get(
            &format!("http://{addr}"),
            "/api/search",
            &[],
            "FCS_TEST_UNUSED_TOKEN",
            Duration::from_secs(2),
            Duration::from_millis(500),
        );
        assert!(matches!(outcome, PlainGetOutcome::TimedOut(_)));
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn handles_content_length_chunked_retry_and_fallbacks() {
        let srv = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}");
        match get(
            &srv,
            "/api/search",
            &[("q", "foo bar".into())],
            "FCS_TEST_UNUSED_TOKEN",
            Duration::from_secs(2),
            Duration::from_secs(2),
        ) {
            PlainGetOutcome::Response {
                status,
                retry_after,
                body,
            } => {
                assert_eq!(status, 200);
                assert_eq!(retry_after, None);
                assert_eq!(body, "{\"ok\":true}");
            }
            _ => panic!("expected Response"),
        }

        let srv = serve_once(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        );
        match get(
            &srv,
            "/api/search",
            &[],
            "FCS_TEST_UNUSED_TOKEN",
            Duration::from_secs(2),
            Duration::from_secs(2),
        ) {
            PlainGetOutcome::Response { status, body, .. } => {
                assert_eq!(status, 200);
                assert_eq!(body, "hello");
            }
            _ => panic!("expected chunked Response"),
        }

        let srv = serve_once(
            b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 3\r\nContent-Length: 4\r\n\r\nbusy",
        );
        match get(
            &srv,
            "/api/search",
            &[],
            "FCS_TEST_UNUSED_TOKEN",
            Duration::from_secs(2),
            Duration::from_secs(2),
        ) {
            PlainGetOutcome::Response {
                status,
                retry_after,
                body,
            } => {
                assert_eq!(status, 503);
                assert_eq!(retry_after, Some(3));
                assert_eq!(body, "busy");
            }
            _ => panic!("expected 503 Response"),
        }

        let srv =
            serve_once(b"HTTP/1.1 302 Found\r\nLocation: /other\r\nContent-Length: 0\r\n\r\n");
        assert!(matches!(
            get(
                &srv,
                "/api/search",
                &[],
                "FCS_TEST_UNUSED_TOKEN",
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            PlainGetOutcome::Fallback
        ));

        let srv = serve_once(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n\x1f\x8b",
        );
        assert!(matches!(
            get(
                &srv,
                "/api/search",
                &[],
                "FCS_TEST_UNUSED_TOKEN",
                Duration::from_secs(2),
                Duration::from_secs(2),
            ),
            PlainGetOutcome::Fallback
        ));
    }
}
