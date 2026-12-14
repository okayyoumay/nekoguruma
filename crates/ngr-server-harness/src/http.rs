//! A minimal HTTP/1.1 client for the server's Web API on the loopback interface: one request per
//! connection, with the answer read until the server closes it. The requests are written by hand,
//! so a test controls every header the local profile's guard checks (design 14.4).

use std::net::SocketAddr;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// An answer of the server: its status, its head (the status line and the headers) and its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub head: String,
    pub body: String,
}

impl Reply {
    /// The value of the first header `name` (any case), trimmed.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case(name).then_some(v.trim())
        })
    }

    /// Splits a whole answer as read from the connection.
    fn parse(buf: &[u8]) -> Reply {
        let text = String::from_utf8_lossy(buf).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {text:?}"));
        Reply {
            status,
            head: head.to_owned(),
            body: body.to_owned(),
        }
    }
}

/// The `Host` header line of a request to the server at `addr`.
pub fn host_header(addr: SocketAddr) -> String {
    format!("Host: 127.0.0.1:{}", addr.port())
}

/// The origin the local profile pins for the server on `port`: `http://127.0.0.1:<port>`, without
/// the port when it is 80 (the server's `local_guard::pinned_origin`).
pub fn pinned_origin(port: u16) -> String {
    if port == 80 {
        "http://127.0.0.1".to_owned()
    } else {
        format!("http://127.0.0.1:{port}")
    }
}

/// Sends `raw` (a full request head ending in a blank line, plus any body) and reads the answer
/// until the server closes the connection, at most ten seconds.
pub async fn exchange(addr: SocketAddr, raw: &str) -> Reply {
    let mut stream = TcpStream::connect(addr)
        .await
        .unwrap_or_else(|e| panic!("connect to {addr}: {e}"));
    stream
        .write_all(raw.as_bytes())
        .await
        .unwrap_or_else(|e| panic!("send to {addr}: {e}"));
    let mut buf = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buf))
        .await
        .expect("the server closes the connection after the answer");
    answer(addr, &buf, read)
}

/// The answer read from `addr`. A read that failed before any byte arrived names its error, so a
/// reset connection is told apart from one the server closed without answering.
fn answer(addr: SocketAddr, buf: &[u8], read: std::io::Result<usize>) -> Reply {
    if buf.is_empty()
        && let Err(e) = read
    {
        panic!(
            "no answer from {addr}: the read failed with {:?} ({e})",
            e.kind()
        );
    }
    Reply::parse(buf)
}

/// Like [`exchange`], but holds back the last `tail` bytes of `raw`: it sends the rest, waits
/// `delay`, sends the tail, waits `delay` again and only then reads. With a `delay` long enough
/// for the server to answer early and end its side, the tail reaches the server after its answer.
/// Returns the answer and the result of the write of the tail.
pub async fn exchange_with_late_tail(
    addr: SocketAddr,
    raw: &str,
    tail: usize,
    delay: Duration,
) -> (Reply, std::io::Result<()>) {
    let mut stream = TcpStream::connect(addr)
        .await
        .unwrap_or_else(|e| panic!("connect to {addr}: {e}"));
    let (first, last) = raw.as_bytes().split_at(raw.len() - tail);
    stream
        .write_all(first)
        .await
        .unwrap_or_else(|e| panic!("send to {addr}: {e}"));
    tokio::time::sleep(delay).await;
    let late = stream.write_all(last).await;
    tokio::time::sleep(delay).await;
    let mut buf = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buf))
        .await
        .expect("the server closes the connection after the answer");
    (answer(addr, &buf, read), late)
}

/// Sends `head` and `body` and reads the answer until the server closes, at most 60 seconds. A
/// failed write is ignored: the server may answer and close before it has read everything. With
/// `half_close` the write side is shut after the body.
pub async fn exchange_bytes(addr: SocketAddr, head: &str, body: &[u8], half_close: bool) -> Reply {
    let mut stream = TcpStream::connect(addr)
        .await
        .unwrap_or_else(|e| panic!("connect to {addr}: {e}"));
    let (mut read, mut write) = stream.split();
    let writing = async {
        let _ = write.write_all(head.as_bytes()).await;
        let _ = write.write_all(body).await;
        if half_close {
            let _ = write.shutdown().await;
        }
    };
    let reading = async {
        let mut buf = Vec::new();
        let _ = read.read_to_end(&mut buf).await;
        buf
    };
    let (_, buf) = tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(writing, reading)
    })
    .await
    .expect("the server answers and closes the connection");
    Reply::parse(&buf)
}

/// A request to the server at `addr` with `headers` (each without its line end) and `body`,
/// closing the connection after the answer, with its `Content-Length`.
pub fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[String],
    body: &str,
) -> String {
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\n{}\r\nConnection: close\r\n",
        host_header(addr)
    );
    for header in headers {
        raw.push_str(header);
        raw.push_str("\r\n");
    }
    raw.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    raw
}

/// Logs the local user `name` in with `password` and returns the session cookie (`name=value`);
/// panics, showing the answer, unless the login succeeds.
pub async fn login(addr: SocketAddr, name: &str, password: &str) -> String {
    let body = serde_json::json!({ "username": name, "password": password }).to_string();
    let headers = [
        format!("Origin: {}", pinned_origin(addr.port())),
        "Content-Type: application/json".to_owned(),
    ];
    let r = exchange(
        addr,
        &request(addr, "POST", "/api/v1/login", &headers, &body),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.head);
    r.header("set-cookie")
        .expect("Set-Cookie")
        .split(';')
        .next()
        .expect("split yields at least one part")
        .to_owned()
}

/// The headers of a complete job request as the operator whose session `cookie` is, with the
/// idempotency key `key`: the pinned Origin, JSON, the key and the session.
pub fn job_headers(addr: SocketAddr, cookie: &str, key: &str) -> Vec<String> {
    vec![
        format!("Origin: {}", pinned_origin(addr.port())),
        "Content-Type: application/json".to_owned(),
        format!("Idempotency-Key: {key}"),
        format!("Cookie: {cookie}"),
    ]
}

/// The request that creates a job from `body` (JSON), with [`job_headers`].
pub fn job_request(addr: SocketAddr, cookie: &str, key: &str, body: &str) -> String {
    request(
        addr,
        "POST",
        "/api/v1/jobs",
        &job_headers(addr, cookie, key),
        body,
    )
}

/// Creates a job (`POST /api/v1/jobs`) as [`job_request`] builds it.
pub async fn post_job(addr: SocketAddr, cookie: &str, key: &str, body: &str) -> Reply {
    exchange(addr, &job_request(addr, cookie, key, body)).await
}

/// The name under which a document is stored: the lowercase hex of its SHA-256.
pub fn document_name(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Stores `bytes` under their own name (`PUT /api/v1/documents/<name>`) as the operator whose
/// session `cookie` is.
pub async fn put_document(addr: SocketAddr, cookie: &str, bytes: &[u8]) -> Reply {
    let head = format!(
        "PUT /api/v1/documents/{} HTTP/1.1\r\n{}\r\nConnection: close\r\nOrigin: {}\r\n\
         Cookie: {cookie}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
        document_name(bytes),
        host_header(addr),
        pinned_origin(addr.port()),
        bytes.len()
    );
    exchange_bytes(addr, &head, bytes, false).await
}
