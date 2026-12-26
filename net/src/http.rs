//! A small threaded HTTP/1.1 server. Every byte here comes from the network.
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 256 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_CONNECTIONS: usize = 32;
// A client reading slower than this is cut off, whatever the size of the body.
const MIN_WRITE_RATE: u64 = 8 * 1024;

const SECURITY_HEADERS: [(&str, &str); 4] = [
    ("X-Content-Type-Options", "nosniff"),
    ("X-Frame-Options", "DENY"),
    ("Referrer-Policy", "no-referrer"),
    ("Cache-Control", "no-store"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    pub message: &'static str,
}

impl HttpError {
    fn new(status: u16, message: &'static str) -> Self {
        HttpError { status, message }
    }
}

#[derive(Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub peer: SocketAddr,
    pub local: SocketAddr,
}

// Cookies and tokens ride in headers and the query, so none of those reach a log.
impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<_> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if ["cookie", "authorization", "proxy-authorization"]
                    .iter()
                    .any(|n| k.eq_ignore_ascii_case(n))
                {
                    format!("{k}: <redacted>")
                } else {
                    format!("{k}: {v}")
                }
            })
            .collect();
        f.debug_struct("Request")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("has_query", &!self.query.is_empty())
            .field("headers", &headers)
            .field("body_len", &self.body.len())
            .field("peer", &self.peer)
            .field("local", &self.local)
            .finish()
    }
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<_> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if k.eq_ignore_ascii_case("set-cookie") {
                    format!("{k}: <redacted>")
                } else {
                    format!("{k}: {v}")
                }
            })
            .collect();
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("headers", &headers)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl Response {
    pub fn new(status: u16) -> Self {
        Response {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn json(status: u16, body: String) -> Self {
        Response {
            body: body.into_bytes(),
            ..Self::new(status)
        }
        .header("Content-Type", "application/json")
    }

    pub fn error(status: u16, message: &str) -> Self {
        Response {
            body: message.as_bytes().to_vec(),
            ..Self::new(status)
        }
        .header("Content-Type", "text/plain; charset=utf-8")
    }

    /// 204 No Content.
    pub fn empty() -> Self {
        Self::new(204)
    }

    pub fn header(mut self, key: &str, value: &str) -> Self {
        self.headers.push((key.to_owned(), value.to_owned()));
        self
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn token_ok(s: &str) -> bool {
    !s.is_empty() && !s.bytes().any(|b| b < 0x20 || b == 0x7f || b == b':')
}

fn value_ok(s: &str) -> bool {
    !s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

fn write_response(
    out: &mut impl Write,
    r: &Response,
    close: bool,
    with_body: bool,
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", r.status, reason(r.status));
    // Headers with line breaks could split the response, so they are dropped.
    let custom: Vec<_> = r
        .headers
        .iter()
        .filter(|(k, v)| token_ok(k) && value_ok(v))
        .filter(|(k, _)| {
            !["content-length", "connection", "transfer-encoding"]
                .iter()
                .any(|n| k.eq_ignore_ascii_case(n))
        })
        .collect();
    for (k, v) in &custom {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    for (k, v) in SECURITY_HEADERS {
        if !custom.iter().any(|(ck, _)| ck.eq_ignore_ascii_case(k)) {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    if r.status != 204 && r.status != 304 && r.status >= 200 {
        head.push_str(&format!("Content-Length: {}\r\n", r.body.len()));
    }
    if close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    // One write for small replies: no tiny packets, no Nagle stall.
    let mut buf = head.into_bytes();
    let send_body = with_body && r.status != 204 && r.status != 304;
    if send_body {
        buf.extend_from_slice(&r.body);
    }
    out.write_all(&buf)?;
    out.flush()
}

fn io_error(e: &io::Error) -> HttpError {
    match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            HttpError::new(408, "request timeout")
        }
        _ => HttpError::new(400, "read error"),
    }
}

/// Reads one request. `None` means the peer closed between requests.
pub fn read_request(
    r: &mut impl BufRead,
    peer: SocketAddr,
    local: SocketAddr,
) -> Result<Option<Request>, HttpError> {
    Ok(read_one(r, peer, local)?.map(|(req, _)| req))
}

// Also says whether the connection may stay open.
fn read_one(
    r: &mut impl BufRead,
    peer: SocketAddr,
    local: SocketAddr,
) -> Result<Option<(Request, bool)>, HttpError> {
    let mut head = Vec::new();
    loop {
        let start = head.len();
        // The cap on every read keeps a line without an end from growing forever.
        let room = (MAX_HEAD + 1 - head.len()) as u64;
        let n = r
            .by_ref()
            .take(room)
            .read_until(b'\n', &mut head)
            .map_err(|e| io_error(&e))?;
        if head.len() > MAX_HEAD {
            return Err(HttpError::new(431, "headers too large"));
        }
        if n == 0 {
            return if head.is_empty() {
                Ok(None)
            } else {
                Err(HttpError::new(400, "incomplete request"))
            };
        }
        if !head.ends_with(b"\n") {
            return Err(HttpError::new(400, "incomplete request"));
        }
        let line = &head[start..];
        if start > 0 && (line == b"\r\n" || line == b"\n") {
            break;
        }
    }

    let mut slots = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut parsed = httparse::Request::new(&mut slots);
    match parsed.parse(&head) {
        Ok(httparse::Status::Complete(n)) if n == head.len() => {}
        Ok(_) => return Err(HttpError::new(400, "bad request")),
        Err(httparse::Error::TooManyHeaders) => {
            return Err(HttpError::new(431, "too many headers"));
        }
        Err(_) => return Err(HttpError::new(400, "bad request")),
    }
    let version = parsed.version.unwrap_or(0);
    let (Some(method), Some(target)) = (parsed.method, parsed.path) else {
        return Err(HttpError::new(400, "bad request"));
    };
    if version > 1 || !target.starts_with('/') {
        return Err(HttpError::new(400, "bad request"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let mut headers = Vec::with_capacity(parsed.headers.len());
    for h in parsed.headers.iter() {
        let value = std::str::from_utf8(h.value).map_err(|_| HttpError::new(400, "bad header"))?;
        headers.push((h.name.to_owned(), value.to_owned()));
    }

    if headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(HttpError::new(501, "transfer-encoding not supported"));
    }
    let mut length: Option<usize> = None;
    for (_, v) in headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
            return Err(HttpError::new(400, "bad content-length"));
        }
        // All digits but too big for a usize is simply too big.
        let n = v.parse::<usize>().unwrap_or(usize::MAX);
        if length.is_some_and(|l| l != n) {
            return Err(HttpError::new(400, "conflicting content-length"));
        }
        length = Some(n);
    }
    let length = length.unwrap_or(0);
    if length > MAX_BODY {
        return Err(HttpError::new(413, "body too large"));
    }

    let mut body = Vec::new();
    r.by_ref()
        .take(length as u64)
        .read_to_end(&mut body)
        .map_err(|e| io_error(&e))?;
    if body.len() != length {
        return Err(HttpError::new(400, "incomplete body"));
    }

    let closes = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("connection")
            && v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close"))
    });
    let keep_alive = version == 1 && !closes;
    let req = Request {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
        body,
        peer,
        local,
    };
    Ok(Some((req, keep_alive)))
}

// Reads against one deadline for the whole request, not one per read call.
struct DeadlineReader {
    stream: TcpStream,
    deadline: Instant,
    got_bytes: bool,
}

impl Read for DeadlineReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        let n = self.stream.read(buf)?;
        self.got_bytes |= n > 0;
        Ok(n)
    }
}

struct DeadlineWriter<'a> {
    stream: &'a TcpStream,
    deadline: Instant,
    // One write call may not block longer than this, however generous the total.
    stall: Duration,
}

impl Write for DeadlineWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_write_timeout(Some(left.min(self.stall)))?;
        let mut s = self.stream;
        s.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// Frees the connection slot however the thread ends, panic included.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn send(stream: &TcpStream, r: &Response, close: bool, with_body: bool, idle: Duration) -> bool {
    let extra = Duration::from_secs(r.body.len() as u64 / MIN_WRITE_RATE);
    let mut w = DeadlineWriter {
        stream,
        deadline: Instant::now() + idle + extra,
        stall: idle,
    };
    write_response(&mut w, r, close, with_body).is_ok()
}

fn handle(
    stream: TcpStream,
    idle: Duration,
    handler: &(dyn Fn(&Request) -> Response + Send + Sync),
) {
    let (Ok(peer), Ok(local)) = (stream.peer_addr(), stream.local_addr()) else {
        return;
    };
    let _ = stream.set_nodelay(true);
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(DeadlineReader {
        stream: read_half,
        deadline: Instant::now(),
        got_bytes: false,
    });
    loop {
        reader.get_mut().deadline = Instant::now() + idle;
        reader.get_mut().got_bytes = false;
        match read_one(&mut reader, peer, local) {
            Ok(None) => return,
            Ok(Some((req, keep_alive))) => {
                let resp = catch_unwind(AssertUnwindSafe(|| handler(&req)));
                let (resp, keep_alive) = match resp {
                    Ok(r) => (r, keep_alive),
                    Err(_) => (Response::error(500, "internal error"), false),
                };
                let head_only = req.method.eq_ignore_ascii_case("HEAD");
                if !send(&stream, &resp, !keep_alive, !head_only, idle) || !keep_alive {
                    break;
                }
            }
            Err(e) => {
                // A silent timeout between requests just closes.
                let quiet =
                    e.status == 408 && !reader.get_ref().got_bytes && reader.buffer().is_empty();
                if !quiet {
                    send(
                        &stream,
                        &Response::error(e.status, e.message),
                        true,
                        true,
                        idle,
                    );
                }
                break;
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

/// Accepts connections until the listener is unusable. At most 32 at once;
/// `idle` bounds the wait for, and the arrival of, each request.
pub fn serve(
    listener: TcpListener,
    idle: Duration,
    handler: Arc<dyn Fn(&Request) -> Response + Send + Sync>,
) {
    serve_limited(listener, idle, handler, MAX_CONNECTIONS);
}

fn serve_limited(
    listener: TcpListener,
    idle: Duration,
    handler: Arc<dyn Fn(&Request) -> Response + Send + Sync>,
    max_connections: usize,
) {
    let active = Arc::new(AtomicUsize::new(0));
    let mut backoff = Duration::from_millis(10);
    loop {
        let stream = match listener.accept() {
            Ok((s, _)) => s,
            // Not listening at all: nothing to retry.
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => return,
            Err(_) => {
                // Out of descriptors and the like: wait instead of spinning.
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(1));
                continue;
            }
        };
        backoff = Duration::from_millis(10);
        if active.fetch_add(1, Ordering::AcqRel) >= max_connections {
            active.fetch_sub(1, Ordering::AcqRel);
            continue; // dropping the stream closes it
        }
        let slot = Slot(active.clone());
        let handler = handler.clone();
        // If spawning fails the closure, and with it the slot and stream, is dropped.
        let _ = std::thread::Builder::new()
            .name("http".into())
            .spawn(move || {
                let _slot = slot;
                handle(stream, idle, handler.as_ref());
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patience::PATIENCE;
    use std::io::{Cursor, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    fn addr(p: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], p))
    }

    fn parse(bytes: &[u8]) -> Result<Option<Request>, HttpError> {
        read_request(&mut Cursor::new(bytes.to_vec()), addr(1), addr(2))
    }

    fn status_of(bytes: &[u8]) -> u16 {
        parse(bytes).unwrap_err().status
    }

    #[test]
    fn get_request() {
        let r = parse(b"GET /a/b?x=1&y=2 HTTP/1.1\r\nHost: h\r\nCookie: c=d\r\n\r\n")
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.method.as_str(), r.path.as_str(), r.query.as_str()),
            ("GET", "/a/b", "x=1&y=2")
        );
        assert_eq!(r.header("cookie"), Some("c=d"));
        assert_eq!(r.header("HOST"), Some("h"));
        assert_eq!(r.header("missing"), None);
        assert!(r.body.is_empty());
        assert_eq!((r.peer, r.local), (addr(1), addr(2)));
    }

    #[test]
    fn post_with_body() {
        let r = parse(b"POST /p HTTP/1.1\r\ncontent-length: 5\r\n\r\nhello")
            .unwrap()
            .unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.query, "");
        assert_eq!(r.body, b"hello");
    }

    #[test]
    fn two_requests_on_one_connection_then_close() {
        let mut c = Cursor::new(
            b"POST /1 HTTP/1.1\r\nContent-Length: 2\r\n\r\nabGET /2 HTTP/1.1\r\n\r\n".to_vec(),
        );
        let a = read_request(&mut c, addr(1), addr(2)).unwrap().unwrap();
        let b = read_request(&mut c, addr(1), addr(2)).unwrap().unwrap();
        assert_eq!((a.path.as_str(), a.body.as_slice()), ("/1", &b"ab"[..]));
        assert_eq!(b.path, "/2");
        assert!(read_request(&mut c, addr(1), addr(2)).unwrap().is_none());
    }

    #[test]
    fn empty_input_is_a_clean_close() {
        assert!(parse(b"").unwrap().is_none());
    }

    #[test]
    fn header_block_limit_is_431() {
        let mut big = b"GET / HTTP/1.1\r\nX: ".to_vec();
        big.extend(std::iter::repeat_n(b'a', 17 * 1024));
        big.extend_from_slice(b"\r\n\r\n");
        assert_eq!(status_of(&big), 431);
        // many small headers
        let mut many = b"GET / HTTP/1.1\r\n".to_vec();
        for i in 0..200 {
            many.extend_from_slice(format!("H{i}: v\r\n").as_bytes());
        }
        many.extend_from_slice(b"\r\n");
        assert_eq!(status_of(&many), 431);
        // a header block just under the limit passes
        let mut ok = b"GET / HTTP/1.1\r\nX: ".to_vec();
        ok.extend(std::iter::repeat_n(b'a', 16 * 1024 - 40));
        ok.extend_from_slice(b"\r\n\r\n");
        assert!(parse(&ok).unwrap().is_some());
    }

    #[test]
    fn body_limit_is_413_before_reading_it() {
        // No body bytes follow, so a 413 proves the body was not read.
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: 262145\r\n\r\n"),
            413
        );
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: 99999999999999999999999\r\n\r\n"),
            413
        );
        let mut ok = b"POST / HTTP/1.1\r\nContent-Length: 262144\r\n\r\n".to_vec();
        ok.extend(std::iter::repeat_n(b'x', 262144));
        assert_eq!(parse(&ok).unwrap().unwrap().body.len(), 262144);
    }

    #[test]
    fn transfer_encoding_is_501() {
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            501
        );
        assert_eq!(
            status_of(
                b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\nabc"
            ),
            501
        );
    }

    #[test]
    fn content_length_must_be_plain_and_consistent() {
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\nabcd"),
            400
        );
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: +3\r\n\r\nabc"),
            400
        );
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: -3\r\n\r\nabc"),
            400
        );
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: 0x3\r\n\r\nabc"),
            400
        );
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: 3, 3\r\n\r\nabc"),
            400
        );
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: \r\n\r\n"),
            400
        );
        let same = parse(b"POST / HTTP/1.1\r\nContent-Length: 3\r\nContent-Length: 3\r\n\r\nabc");
        assert_eq!(same.unwrap().unwrap().body, b"abc");
    }

    #[test]
    fn truncated_input_is_400() {
        assert_eq!(
            status_of(b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc"),
            400
        );
        assert_eq!(status_of(b"GET / HTTP/1.1\r\nHost: h\r\n"), 400);
        assert_eq!(status_of(b"GET / HT"), 400);
    }

    #[test]
    fn malformed_requests_are_400() {
        assert_eq!(status_of(b"\x00\x01\x02\r\n\r\n"), 400);
        assert_eq!(status_of(b"GET / HTTP/2.0\r\n\r\n"), 400);
        assert_eq!(status_of(b"GET http://x/ HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status_of(b"GET * HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status_of(b"GET / HTTP/1.1\r\nBad Header: x\r\n\r\n"), 400);
        assert_eq!(status_of(b"GET / HTTP/1.1\r\nX: \xff\xfe\r\n\r\n"), 400);
    }

    #[test]
    fn keep_alive_rules() {
        let ka = |bytes: &[u8]| {
            read_one(&mut Cursor::new(bytes.to_vec()), addr(1), addr(2))
                .unwrap()
                .unwrap()
                .1
        };
        assert!(ka(b"GET / HTTP/1.1\r\n\r\n"));
        assert!(!ka(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n"));
        assert!(!ka(
            b"GET / HTTP/1.1\r\nConnection: Keep-Alive, CLOSE\r\n\r\n"
        ));
        assert!(!ka(b"GET / HTTP/1.0\r\n\r\n"));
        assert!(!ka(b"GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n"));
    }

    #[test]
    fn response_bytes() {
        let mut out = Vec::new();
        let r = Response::json(200, "{}".into()).header("Cache-Control", "max-age=5");
        write_response(&mut out, &r, false, true).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(s.contains("Content-Type: application/json\r\n"));
        assert!(s.contains("Content-Length: 2\r\n"));
        assert!(s.contains("X-Content-Type-Options: nosniff\r\n"));
        assert!(s.contains("X-Frame-Options: DENY\r\n"));
        assert!(s.contains("Referrer-Policy: no-referrer\r\n"));
        // A handler's own value replaces the default instead of doubling it.
        assert!(s.contains("Cache-Control: max-age=5\r\n") && !s.contains("no-store"));
        assert!(!s.contains("Connection: close"));
        assert!(s.ends_with("\r\n\r\n{}"));

        let mut out = Vec::new();
        write_response(&mut out, &Response::error(404, "nope"), true, true).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("HTTP/1.1 404 Not Found\r\n"));
        assert!(s.contains("Connection: close\r\n") && s.contains("Cache-Control: no-store\r\n"));
        assert!(s.ends_with("nope"));

        // HEAD: same headers, no body. 204: no Content-Length.
        let mut out = Vec::new();
        write_response(&mut out, &Response::error(404, "nope"), false, false).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("Content-Length: 4\r\n") && s.ends_with("\r\n\r\n"));
        let mut out = Vec::new();
        write_response(&mut out, &Response::empty(), false, true).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(s.starts_with("HTTP/1.1 204 No Content\r\n") && !s.contains("Content-Length"));
    }

    #[test]
    fn header_injection_is_dropped() {
        let mut out = Vec::new();
        let r = Response::new(200)
            .header("X-A", "ok\r\nSet-Cookie: evil=1")
            .header("X-B\r\nY", "v");
        write_response(&mut out, &r, false, true).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(!s.contains("evil") && !s.contains("X-B") && !s.contains("X-A"));
    }

    #[test]
    fn debug_output_hides_secrets() {
        let req = Request {
            method: "GET".into(),
            path: "/x".into(),
            query: "token=TOKENVALUE".into(),
            headers: vec![
                ("Cookie".into(), "tailremote_session=COOKIEVALUE".into()),
                ("authorization".into(), "Bearer BEARERVALUE".into()),
                ("Host".into(), "myhost".into()),
            ],
            body: b"BODYBYTES".to_vec(),
            peer: addr(1),
            local: addr(2),
        };
        let d = format!("{req:?}");
        for secret in ["TOKENVALUE", "COOKIEVALUE", "BEARERVALUE", "BODYBYTES"] {
            assert!(!d.contains(secret), "{d}");
        }
        assert!(
            d.contains("myhost") && d.contains("/x") && d.contains("body_len: 9"),
            "{d}"
        );
        let resp = Response::error(200, "BODYBYTES").header("Set-Cookie", "s=COOKIEVALUE");
        let d = format!("{resp:?}");
        assert!(
            !d.contains("COOKIEVALUE") && !d.contains("BODYBYTES"),
            "{d}"
        );
    }

    // ---- serve ----

    // For servers that must not close a connection for being idle while a client waits.
    const LONG_IDLE: Duration = PATIENCE.saturating_mul(2);

    fn start(
        idle: Duration,
        handler: Arc<dyn Fn(&Request) -> Response + Send + Sync>,
    ) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        std::thread::spawn(move || serve(l, idle, handler));
        a
    }

    fn echo() -> Arc<dyn Fn(&Request) -> Response + Send + Sync> {
        Arc::new(|r| {
            Response::json(
                200,
                format!("{{\"path\":\"{}\",\"local\":\"{}\"}}", r.path, r.local),
            )
        })
    }

    fn client(a: SocketAddr) -> TcpStream {
        let s = TcpStream::connect(a).unwrap();
        s.set_read_timeout(Some(PATIENCE)).unwrap();
        s
    }

    // Reads one response with a Content-Length body; returns (head, body).
    fn read_response(s: &mut TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            assert_eq!(
                s.read(&mut b).unwrap(),
                1,
                "closed early: {:?}",
                String::from_utf8_lossy(&buf)
            );
            buf.push(b[0]);
        }
        let head = String::from_utf8(buf).unwrap();
        let n: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .map_or(0, |v| v.parse().unwrap());
        let mut body = vec![0u8; n];
        s.read_exact(&mut body).unwrap();
        (head, String::from_utf8(body).unwrap())
    }

    // Waits for the server to close or reset the connection. Giving up is not that.
    fn is_closed(s: &mut TcpStream) -> bool {
        let mut b = [0u8; 1];
        says_closed(&s.read(&mut b))
    }

    fn says_closed(read: &io::Result<usize>) -> bool {
        use io::ErrorKind::{TimedOut, WouldBlock};
        match read {
            Ok(n) => *n == 0,
            Err(e) => !matches!(e.kind(), WouldBlock | TimedOut),
        }
    }

    #[test]
    fn serves_many_requests_on_one_connection_with_local_addr() {
        let a = start(LONG_IDLE, echo());
        let mut c = client(a);
        for p in ["/one", "/two"] {
            c.write_all(format!("GET {p} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .unwrap();
            let (head, body) = read_response(&mut c);
            assert!(head.starts_with("HTTP/1.1 200 OK"));
            assert!(body.contains(p) && body.contains(&a.to_string()), "{body}");
        }
        c.write_all(b"GET /bye HTTP/1.1\r\nConnection: close\r\n\r\n")
            .unwrap();
        let (head, _) = read_response(&mut c);
        assert!(head.contains("Connection: close"));
        assert!(is_closed(&mut c));
    }

    #[test]
    fn http10_gets_one_response_then_close() {
        let a = start(LONG_IDLE, echo());
        let mut c = client(a);
        c.write_all(b"GET /x HTTP/1.0\r\n\r\n").unwrap();
        read_response(&mut c);
        assert!(is_closed(&mut c));
    }

    #[test]
    fn errors_are_answered_then_closed() {
        let a = start(LONG_IDLE, echo());
        let mut c = client(a);
        c.write_all(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        let (head, _) = read_response(&mut c);
        assert!(head.starts_with("HTTP/1.1 501"), "{head}");
        assert!(is_closed(&mut c));
    }

    #[test]
    fn head_request_has_no_body() {
        let a = start(LONG_IDLE, echo());
        let mut c = client(a);
        c.write_all(b"HEAD /h HTTP/1.1\r\n\r\n").unwrap();
        let mut buf = Vec::new();
        while !buf.ends_with(b"\r\n\r\n") {
            let mut b = [0u8; 1];
            assert_eq!(c.read(&mut b).unwrap(), 1);
            buf.push(b[0]);
        }
        // Next request on the same connection still gets a clean answer.
        c.write_all(b"GET /g HTTP/1.1\r\n\r\n").unwrap();
        let (_, body) = read_response(&mut c);
        assert!(body.contains("/g"));
    }

    #[test]
    fn thirty_third_connection_is_closed_at_once() {
        let a = start(LONG_IDLE, echo());
        let mut held: Vec<TcpStream> = (0..32).map(|_| client(a)).collect();
        // Make sure all 32 are really accepted: each answers a request.
        for c in &mut held {
            c.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
            read_response(c);
        }
        // A server that let it wait would close it only after `LONG_IDLE`.
        let mut extra = client(a);
        assert!(is_closed(&mut extra));
        // Freeing a slot lets a new connection in.
        drop(held.pop());
        let deadline = Instant::now() + PATIENCE;
        loop {
            let mut c = client(a);
            c.write_all(b"GET /ok HTTP/1.1\r\n\r\n").unwrap();
            let mut b = [0u8; 1];
            if matches!(c.read(&mut b), Ok(1)) {
                break;
            }
            assert!(Instant::now() < deadline, "slot never freed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn silent_connection_closes_after_idle() {
        let a = start(Duration::from_millis(200), echo());
        // Taken first, because the server may accept before `client` returns.
        let t = Instant::now();
        let mut c = client(a);
        assert!(is_closed(&mut c));
        // Not at once. Timers may be a little early.
        let e = t.elapsed();
        assert!(e >= Duration::from_millis(150), "{e:?}");
    }

    #[test]
    fn slow_drip_request_cannot_outlive_idle() {
        let req = b"GET /slow HTTP/1.1\r\nHost: x\r\nX-Pad: aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\r\n\r\n";
        // The first byte is there before the server is. A connection without one gets no answer.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = client(l.local_addr().unwrap());
        c.write_all(&req[..1]).unwrap();
        // A browser reads while it sends. Reading only at the end loses the 408 on
        // Windows (and Wine): the server has closed by then, and the reset that the
        // next byte brings throws away what was received but not yet read.
        let mut reader = c.try_clone().unwrap();
        let answered = Arc::new(AtomicBool::new(false));
        let reading = std::thread::spawn({
            let answered = answered.clone();
            move || {
                let mut rest = Vec::new();
                let mut buf = [0u8; 256];
                // The server answers 408 and closes; read to the end of the stream.
                loop {
                    match reader.read(&mut buf) {
                        Ok(n @ 1..) => rest.extend_from_slice(&buf[..n]),
                        end => return (rest, says_closed(&end)),
                    }
                    answered.store(true, Ordering::Relaxed);
                }
            }
        });
        std::thread::spawn(move || serve(l, Duration::from_millis(300), echo()));
        // Sending all of it takes at least 1.9 s. A server that is too patient then answers 200.
        for b in &req[1..] {
            if answered.load(Ordering::Relaxed) || c.write_all(&[*b]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let (rest, closed) = reading.join().unwrap();
        assert!(
            String::from_utf8_lossy(&rest).starts_with("HTTP/1.1 408"),
            "{rest:?}"
        );
        assert!(closed);
    }

    #[test]
    fn idle_applies_between_requests() {
        // The request is there before the server is, or a slow client could be the idle one.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = client(l.local_addr().unwrap());
        c.write_all(b"GET /a HTTP/1.1\r\n\r\n").unwrap();
        std::thread::spawn(move || serve(l, Duration::from_millis(300), echo()));
        read_response(&mut c);
        assert!(is_closed(&mut c));
    }

    #[test]
    fn panicking_handler_is_survived_and_frees_its_slot() {
        let h: Arc<dyn Fn(&Request) -> Response + Send + Sync> = Arc::new(|r| {
            if r.path == "/boom" {
                panic!("test panic");
            }
            Response::json(200, "{}".into())
        });
        let a = start(LONG_IDLE, h);
        // More panics than slots: any leak would show up as a refused connection.
        for _ in 0..40 {
            let mut c = client(a);
            c.write_all(b"GET /boom HTTP/1.1\r\n\r\n").unwrap();
            let (head, _) = read_response(&mut c);
            assert!(head.starts_with("HTTP/1.1 500"), "{head}");
            assert!(is_closed(&mut c));
        }
        let mut c = client(a);
        c.write_all(b"GET /fine HTTP/1.1\r\n\r\n").unwrap();
        let (head, _) = read_response(&mut c);
        assert!(head.starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn client_that_stops_reading_loses_its_slot() {
        // One large reply is not enough to block a write everywhere: Windows takes a single send
        // whole, however large, while little is queued (Microsoft KB 214397 and KB 227672). So
        // the client asks many times and reads nothing. The replies then pile up until a write
        // blocks, on every system.
        const BODY: usize = 1024 * 1024;
        const REQUESTS: usize = 64;
        let h: Arc<dyn Fn(&Request) -> Response + Send + Sync> = Arc::new(|r| {
            let size = if r.path == "/big" { BODY } else { 2 };
            Response::json(200, "0".repeat(size))
        });
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        std::thread::spawn(move || serve_limited(l, Duration::from_secs(1), h, 1));

        let mut stalled = client(a);
        stalled
            .write_all("GET /big HTTP/1.1\r\n\r\n".repeat(REQUESTS).as_bytes())
            .unwrap();
        // The only slot is busy writing to a client that never reads.
        std::thread::sleep(Duration::from_millis(100));
        let mut refused = client(a);
        assert!(is_closed(&mut refused));

        // Once the write gives up the slot comes back.
        let deadline = Instant::now() + PATIENCE;
        loop {
            let mut c = client(a);
            // A refused connection may already be closed when we write.
            let _ = c.write_all(b"GET /tiny HTTP/1.1\r\nConnection: close\r\n\r\n");
            let mut b = [0u8; 1];
            if matches!(c.read(&mut b), Ok(1)) {
                break;
            }
            assert!(Instant::now() < deadline, "slot never freed");
            std::thread::sleep(Duration::from_millis(50));
        }
        // The stalled client was cut off, not served to the end.
        let mut got = 0usize;
        let mut buf = vec![0u8; BODY];
        while let Ok(n) = stalled.read(&mut buf) {
            if n == 0 {
                break;
            }
            got += n;
        }
        assert!(
            got < REQUESTS * BODY,
            "every reply was delivered: {got} bytes"
        );
    }
}
