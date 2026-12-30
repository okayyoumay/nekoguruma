//! The S3 store's units (ADR-492), against a scripted loopback listener that stands in for the
//! object server and serves TLS under a certificate of its own (ADR-505): it records every
//! request and answers as the test says. They need no database
//! and no RustFS, so every platform's CI runs them. The real object server is tested in
//! `tests/postgres/storage_s3.rs`.

use std::io::ErrorKind;

use ngr_pinned_tls::test_server::{Acceptor, Identity, Key};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use super::*;

// ---------------------------------------------------------------------------------------------
// The scripted listener

/// One request the listener received.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or_default()
    }

    /// The parameters of the query that are not the signature's, in the order sent.
    fn params(&self) -> Vec<&str> {
        self.target
            .split_once('?')
            .map(|(_, query)| {
                query
                    .split('&')
                    .filter(|p| !p.starts_with("X-Amz-"))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The raw (percent-encoded) value of a query parameter.
    fn param(&self, name: &str) -> Option<&str> {
        self.target
            .split_once('?')?
            .1
            .split('&')
            .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))
    }

    fn has_param(&self, name: &str) -> bool {
        self.target
            .split_once('?')
            .is_some_and(|(_, q)| q.split('&').any(|p| p.split('=').next() == Some(name)))
    }

    /// Which S3 operation the request is.
    fn op(&self) -> &'static str {
        let bucket = self.path() == "/nekoguruma/" || self.path() == "/nekoguruma";
        match (self.method.as_str(), bucket) {
            ("HEAD", true) => "head-bucket",
            ("PUT", true) => "create-bucket",
            ("GET", true) if self.has_param("uploads") => "list-uploads",
            ("POST", false) if self.has_param("uploads") => "create-upload",
            ("POST", false) if self.has_param("uploadId") => "complete",
            ("GET", false) if self.has_param("uploadId") => "list-parts",
            ("PUT", false) if self.has_param("uploadId") => "upload-part",
            ("DELETE", false) if self.has_param("uploadId") => "abort",
            ("HEAD", false) => "head-object",
            ("GET", false) => "get-object",
            ("DELETE", false) => "delete-object",
            _ => "unknown",
        }
    }
}

/// What the listener does with a request.
enum Step {
    /// A complete answer.
    Reply { status: u16, body: Vec<u8> },
    /// A complete answer with an `x-amz-request-id` header.
    Named {
        status: u16,
        request_id: String,
        body: Vec<u8>,
    },
    /// An answer whose body is `length` bytes long, of which `send` is sent; then the connection is
    /// held open (`hold`) or closed.
    Stream {
        status: u16,
        length: usize,
        send: Vec<u8>,
        hold: bool,
    },
    /// The head of an answer with an `x-amz-request-id` header, whose body never comes: the
    /// connection is held open.
    Stalled {
        status: u16,
        request_id: &'static str,
    },
    /// An answer with no length, `body` after the head, which the end of the connection ends. The
    /// connection is closed without a TLS close_notify.
    CloseDelimited { status: u16, body: Vec<u8> },
    /// Reads the request and never answers.
    Hang,
    /// Waits for a permit, then does the step.
    After(Arc<Semaphore>, Box<Step>),
}

fn reply(status: u16, body: impl Into<Vec<u8>>) -> Step {
    Step::Reply {
        status,
        body: body.into(),
    }
}

fn named(status: u16, request_id: &str, body: impl Into<Vec<u8>>) -> Step {
    Step::Named {
        status,
        request_id: request_id.to_owned(),
        body: body.into(),
    }
}

fn error_body(code: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code>\
         <Message>SERVER-SAID-THIS</Message><Resource>RESOURCE-TEXT</Resource></Error>"
    )
}

type Responder = dyn Fn(&Seen, usize) -> Step + Send + Sync;

/// The TLS identity a scripted peer serves, and the pin of its certificate.
struct Peer {
    acceptor: Acceptor,
    pin: CertPin,
}

impl Peer {
    fn new() -> Peer {
        Peer::of(&Identity::generate(Key::P256))
    }

    fn of(identity: &Identity) -> Peer {
        Peer {
            acceptor: Acceptor::new(identity),
            pin: CertPin::of_certificate(identity.certificate()),
        }
    }

    /// Accepts one connection on `listener` and runs the handshake.
    async fn accept(&self, listener: &TcpListener) -> impl AsyncRead + AsyncWrite + Unpin {
        let (stream, _) = listener.accept().await.unwrap();
        self.acceptor.accept(stream).await.unwrap()
    }
}

/// The listener: every request is recorded, then answered by `responder(request, index)`.
struct Fake {
    port: u16,
    /// The pin of the certificate the listener serves (the real one, unless the listener is an
    /// impostor).
    pin: CertPin,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// Every byte read from a connection after its handshake (all of them, for a plain peer).
    raw: Arc<Mutex<Vec<u8>>>,
    task: JoinHandle<()>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fake {
    /// A listener with a certificate of its own.
    async fn start(responder: impl Fn(&Seen, usize) -> Step + Send + Sync + 'static) -> Fake {
        let peer = Peer::new();
        Fake::serving(peer.acceptor, peer.pin, responder).await
    }

    /// A listener that serves `acceptor`; `pin` is the pin a store of the test is given.
    async fn serving(
        acceptor: Acceptor,
        pin: CertPin,
        responder: impl Fn(&Seen, usize) -> Step + Send + Sync + 'static,
    ) -> Fake {
        Fake::listen(
            pin,
            move |stream, responder, recorded, raw| {
                let acceptor = acceptor.clone();
                async move {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        let _ = serve(stream, responder, recorded, raw).await;
                    }
                }
            },
            responder,
        )
        .await
    }

    /// A listener that does not speak TLS: it answers whatever it first reads with a plain
    /// HTTP 200 and closes.
    async fn plain(pin: CertPin) -> Fake {
        Fake::listen(
            pin,
            |mut stream, _, _, raw| async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                raw.lock().unwrap().extend_from_slice(&buf[..n]);
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            },
            |_, _| reply(200, ""),
        )
        .await
    }

    async fn listen<F, Fut>(
        pin: CertPin,
        handle: F,
        responder: impl Fn(&Seen, usize) -> Step + Send + Sync + 'static,
    ) -> Fake
    where
        F: Fn(TcpStream, Arc<Responder>, Arc<Mutex<Vec<Seen>>>, Arc<Mutex<Vec<u8>>>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let responder: Arc<Responder> = Arc::new(responder);
        let (recorded, read) = (Arc::clone(&seen), Arc::clone(&raw));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(handle(
                    stream,
                    Arc::clone(&responder),
                    Arc::clone(&recorded),
                    Arc::clone(&read),
                ));
            }
        });
        Fake {
            port,
            pin,
            seen,
            raw,
            task,
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn ops(&self) -> Vec<&'static str> {
        self.seen().iter().map(Seen::op).collect()
    }

    /// What the listener read after the handshake, as text.
    fn raw_text(&self) -> String {
        String::from_utf8_lossy(&self.raw.lock().unwrap()).into_owned()
    }
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    responder: Arc<Responder>,
    recorded: Arc<Mutex<Vec<Seen>>>,
    raw: Arc<Mutex<Vec<u8>>>,
) -> std::io::Result<()> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        raw.lock().unwrap().extend_from_slice(&buf[..n]);
        data.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let method = request_line.next().unwrap_or_default().to_owned();
    let target = request_line.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    while data.len() < head_end + length {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        raw.lock().unwrap().extend_from_slice(&buf[..n]);
        data.extend_from_slice(&buf[..n]);
    }
    let seen = Seen {
        method,
        target,
        headers,
        body: data[head_end..].to_vec(),
    };
    let index = {
        let mut all = recorded.lock().unwrap();
        all.push(seen.clone());
        all.len() - 1
    };
    let mut step = responder(&seen, index);
    loop {
        match step {
            Step::After(gate, next) => {
                gate.acquire().await.unwrap().forget();
                step = *next;
            }
            Step::Reply { status, body } => {
                return answer(stream, &seen.method, status, "", &body).await;
            }
            Step::Named {
                status,
                request_id,
                body,
            } => {
                let header = format!("x-amz-request-id: {request_id}\r\n");
                return answer(stream, &seen.method, status, &header, &body).await;
            }
            Step::Stream {
                status,
                length,
                send,
                hold,
            } => {
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
                );
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(&send).await?;
                stream.flush().await?;
                if hold {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                return Ok(());
            }
            Step::Stalled { status, request_id } => {
                let head = format!(
                    "HTTP/1.1 {status} X\r\nx-amz-request-id: {request_id}\r\n\
                     content-length: 100\r\nconnection: close\r\n\r\n"
                );
                stream.write_all(head.as_bytes()).await?;
                stream.flush().await?;
                tokio::time::sleep(Duration::from_secs(60)).await;
                return Ok(());
            }
            Step::CloseDelimited { status, body } => {
                let head = format!("HTTP/1.1 {status} X\r\nconnection: close\r\n\r\n");
                stream.write_all(head.as_bytes()).await?;
                stream.write_all(&body).await?;
                stream.flush().await?;
                return Ok(());
            }
            Step::Hang => {
                tokio::time::sleep(Duration::from_secs(60)).await;
                return Ok(());
            }
        }
    }
}

/// Writes a complete answer, with `headers` (whole lines) in its head; a HEAD gets no body.
async fn answer(
    mut stream: impl AsyncWrite + Unpin,
    method: &str,
    status: u16,
    headers: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    if method != "HEAD" {
        stream.write_all(body).await?;
    }
    stream.shutdown().await
}

// ---------------------------------------------------------------------------------------------
// Helpers

/// The credentials of a store under test.
fn credentials() -> Credentials {
    let dir = tempfile::tempdir().unwrap();
    Credentials::load_or_create(dir.path()).unwrap()
}

/// Bounds that keep a test short: 10-byte parts, 1000-byte objects, short waits.
fn fast() -> Tuning {
    Tuning {
        ready_timeout: Duration::from_millis(600),
        retry_interval: Duration::from_millis(10),
        request_timeout: Duration::from_secs(5),
        read_idle_timeout: Duration::from_millis(300),
        url_expiry: Duration::from_secs(60),
        page_size: 1000,
        max_xml_bytes: 64 * 1024,
        max_error_bytes: 4 * 1024,
        min_part_bytes: 10,
        max_object_bytes: 1000,
        complete_retry_delays: vec![Duration::from_millis(1), Duration::from_millis(2)],
    }
}

fn store_with(port: u16, pin: &CertPin, tuning: Tuning) -> S3Store {
    store_with_credentials(port, pin, &credentials(), tuning)
}

fn store_with_credentials(
    port: u16,
    pin: &CertPin,
    creds: &Credentials,
    tuning: Tuning,
) -> S3Store {
    S3Store {
        inner: Arc::new(Inner::new(port, creds, pin, "nekoguruma", tuning).unwrap()),
    }
}

fn store(fake: &Fake) -> S3Store {
    store_with(fake.port, &fake.pin, fast())
}

/// A pin for a store that is never connected (presigning does no I/O).
fn any_pin() -> CertPin {
    CertPin::of_certificate(b"no certificate")
}

fn upload() -> Upload {
    Upload {
        key: ObjectKey::generate().unwrap(),
        id: UploadId::parse("upload-id-1").unwrap(),
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(bytes));
    out
}

const NS: &str = "xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"";

fn parts_xml(parts: &[(u16, u64)], next: Option<u16>) -> String {
    let mut text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListPartsResult {NS}><Bucket>b</Bucket>\
         <Key>k</Key><UploadId>u</UploadId><MaxParts>1000</MaxParts>\
         <IsTruncated>{}</IsTruncated>",
        next.is_some()
    );
    if let Some(next) = next {
        text.push_str(&format!(
            "<NextPartNumberMarker>{next}</NextPartNumberMarker>"
        ));
    }
    for (number, size) in parts {
        text.push_str(&format!(
            "<Part><PartNumber>{number}</PartNumber>\
             <LastModified>2026-11-18T00:00:00.000Z</LastModified>\
             <ETag>\"etag-{number}\"</ETag><Size>{size}</Size></Part>"
        ));
    }
    text.push_str("</ListPartsResult>");
    text
}

fn complete_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CompleteMultipartUploadResult {NS}>\
         <Location>l</Location><Bucket>b</Bucket><Key>k</Key><ETag>\"done\"</ETag>\
         </CompleteMultipartUploadResult>"
    )
}

fn uploads_xml(entries: &[(&str, &str)], next: Option<(&str, &str)>) -> String {
    let mut text = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListMultipartUploadsResult {NS}>\
         <Bucket>b</Bucket><KeyMarker></KeyMarker><UploadIdMarker></UploadIdMarker>\
         <MaxUploads>1000</MaxUploads><IsTruncated>{}</IsTruncated>",
        next.is_some()
    );
    if let Some((key, id)) = next {
        text.push_str(&format!(
            "<NextKeyMarker>{key}</NextKeyMarker><NextUploadIdMarker>{id}</NextUploadIdMarker>"
        ));
    }
    for (key, id) in entries {
        text.push_str(&format!(
            "<Upload><Key>{key}</Key><UploadId>{id}</UploadId>\
             <Initiator><ID>x</ID></Initiator><StorageClass>STANDARD</StorageClass>\
             <Initiated>2026-11-18T10:00:00.000Z</Initiated></Upload>"
        ));
    }
    text.push_str("</ListMultipartUploadsResult>");
    text
}

fn create_xml(id: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><InitiateMultipartUploadResult {NS}>\
         <Bucket>b</Bucket><Key>k</Key><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
    )
}

fn empty_uploads() -> String {
    uploads_xml(&[], None)
}

async fn read_all(body: ObjectBody) -> std::io::Result<Vec<u8>> {
    let mut reader = body.reader;
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await?;
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Open: the bucket

#[tokio::test]
async fn open_finds_an_existing_bucket_with_one_head() {
    let fake = Fake::start(|_, _| reply(200, "")).await;
    let _store = S3Store::open(fake.port, &credentials(), &fake.pin, "nekoguruma", fast())
        .await
        .unwrap();
    assert_eq!(fake.ops(), ["head-bucket"]);
}

#[tokio::test]
async fn open_creates_an_absent_bucket_with_an_empty_body_and_content_length_zero() {
    let fake = Fake::start(|seen, _| match seen.op() {
        "head-bucket" => reply(404, ""),
        _ => reply(200, ""),
    })
    .await;
    S3Store::open(fake.port, &credentials(), &fake.pin, "nekoguruma", fast())
        .await
        .unwrap();
    assert_eq!(fake.ops(), ["head-bucket", "create-bucket"]);
    let create = &fake.seen()[1];
    assert_eq!(create.header("content-length"), Some("0"));
    assert!(create.body.is_empty());
    assert_eq!(create.header("connection"), Some("close"));
    assert_eq!(
        create.header("host"),
        Some(format!("127.0.0.1:{}", fake.port).as_str())
    );
    assert!(create.target.contains("X-Amz-Signature="));
}

#[tokio::test]
async fn a_bucket_that_is_ours_already_counts_as_present_and_another_owner_is_refused() {
    let ours = Fake::start(|seen, _| match seen.op() {
        "head-bucket" => reply(404, ""),
        _ => reply(409, error_body("BucketAlreadyOwnedByYou")),
    })
    .await;
    S3Store::open(ours.port, &credentials(), &ours.pin, "nekoguruma", fast())
        .await
        .unwrap();
    let theirs = Fake::start(|seen, _| match seen.op() {
        "head-bucket" => reply(404, ""),
        _ => reply(409, error_body("BucketAlreadyExists")),
    })
    .await;
    let error = S3Store::open(
        theirs.port,
        &credentials(),
        &theirs.pin,
        "nekoguruma",
        fast(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, StoreError::Refused { .. }), "{error}");
    assert_eq!(theirs.ops(), ["head-bucket", "create-bucket"]);
}

#[tokio::test]
async fn a_refused_head_ends_the_open_at_once() {
    for status in [401, 403] {
        let fake = Fake::start(move |_, _| reply(status, error_body("AccessDenied"))).await;
        let error = S3Store::open(fake.port, &credentials(), &fake.pin, "nekoguruma", fast())
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::Refused { .. }), "{error}");
        assert_eq!(fake.seen().len(), 1);
    }
    // An unexpected 4xx is no reason to retry either.
    let fake = Fake::start(|_, _| reply(400, "")).await;
    let error = S3Store::open(fake.port, &credentials(), &fake.pin, "nekoguruma", fast())
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 400, .. }),
        "{error}"
    );
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn a_server_that_is_not_up_yet_is_retried_until_it_is() {
    let fake = Fake::start(|_, index| {
        if index < 3 {
            reply(503, "")
        } else {
            reply(200, "")
        }
    })
    .await;
    S3Store::open(fake.port, &credentials(), &fake.pin, "nekoguruma", fast())
        .await
        .unwrap();
    assert_eq!(fake.ops().len(), 4);
}

#[tokio::test]
async fn a_server_that_stays_down_fails_when_the_budget_is_spent() {
    let fake = Fake::start(|_, _| reply(503, "")).await;
    let began = std::time::Instant::now();
    let error = S3Store::open(fake.port, &credentials(), &fake.pin, "nekoguruma", fast())
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 503, .. }),
        "{error}"
    );
    assert!(began.elapsed() < Duration::from_secs(5));
    assert!(fake.seen().len() > 2, "retried");
    // A listener that never answers is cut by the budget too, and the error is an I/O one.
    let hang = Fake::start(|_, _| Step::Hang).await;
    let error = S3Store::open(hang.port, &credentials(), &hang.pin, "nekoguruma", fast())
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            StoreError::Io {
                kind: ErrorKind::TimedOut,
                ..
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn a_port_nothing_listens_on_fails_with_an_io_error() {
    // A socket that is bound and never listens refuses connects and keeps the port taken (the
    // refusal of a connect to a closed port takes seconds on Windows, so there the budget is
    // what ends this).
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket
        .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
        .unwrap();
    let port = socket.local_addr().unwrap().port();
    let peer = Peer::new();
    let error = S3Store::open(port, &credentials(), &peer.pin, "nekoguruma", fast())
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::Io { .. }), "{error}");
    #[cfg(unix)]
    assert!(
        matches!(
            error,
            StoreError::Io {
                kind: ErrorKind::ConnectionRefused,
                ..
            }
        ),
        "{error}"
    );
    // The same port starts listening after a while: the refused connects were retried.
    let acceptor = peer.acceptor.clone();
    let server = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let listener = socket.listen(16).unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = acceptor.accept(stream).await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        stream
            .write_all(b"HTTP/1.1 200 X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
    });
    let mut tuning = fast();
    tuning.ready_timeout = Duration::from_secs(5);
    S3Store::open(port, &credentials(), &peer.pin, "nekoguruma", tuning)
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn a_bucket_name_the_store_does_not_accept_is_refused_before_any_request() {
    let fake = Fake::start(|_, _| reply(200, "")).await;
    for bad in ["", "ab", "Upper", "-x-", "health", "a/b"] {
        let error = S3Store::open(fake.port, &credentials(), &fake.pin, bad, fast())
            .await
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Refused { .. }),
            "{bad}: {error}"
        );
    }
    assert!(fake.seen().is_empty());
}

// ---------------------------------------------------------------------------------------------
// The HTTP rules

#[tokio::test]
async fn begin_sends_an_empty_post_with_content_length_zero_and_reads_the_id() {
    let fake = Fake::start(|_, _| reply(200, create_xml("abc123"))).await;
    let store = store(&fake);
    let started = store.begin().await.unwrap();
    assert_eq!(started.id.expose(), "abc123");
    let seen = &fake.seen()[0];
    assert_eq!(seen.op(), "create-upload");
    assert_eq!(seen.header("content-length"), Some("0"));
    assert!(seen.path().ends_with(started.key.as_str()));
    assert_eq!(seen.header("connection"), Some("close"));
}

#[tokio::test]
async fn every_request_uses_a_connection_of_its_own() {
    let fake = Fake::start(|seen, _| match seen.op() {
        "list-uploads" => reply(200, empty_uploads()),
        _ => reply(204, ""),
    })
    .await;
    let store = store(&fake);
    let key = ObjectKey::generate().unwrap();
    store.delete(&key).await.unwrap();
    store.delete(&key).await.unwrap();
    assert_eq!(fake.seen().len(), 4);
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let fake = Fake::start(|_, _| reply(307, "")).await;
    let store = store(&fake);
    let error = store.begin().await.unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 307, .. }),
        "{error}"
    );
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn a_control_request_is_bounded_by_the_request_timeout() {
    let fake = Fake::start(|_, _| Step::Hang).await;
    let mut tuning = fast();
    tuning.request_timeout = Duration::from_millis(200);
    let store = store_with(fake.port, &fake.pin, tuning);
    let began = std::time::Instant::now();
    let error = store.begin().await.unwrap_err();
    assert!(
        matches!(
            error,
            StoreError::Io {
                kind: ErrorKind::TimedOut,
                ..
            }
        ),
        "{error}"
    );
    assert!(began.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn an_xml_answer_over_the_bound_is_refused_and_an_error_body_over_its_bound_is_cut() {
    // A valid answer padded past the XML bound (64 KiB here) with a comment: it would parse
    // without the bound.
    let padded = create_xml("abc123").replace(
        "<Bucket>",
        &format!("<!-- {} --><Bucket>", "x".repeat(100 * 1024)),
    );
    CreateMultipartUpload::parse_response(&padded).unwrap();
    let fake = Fake::start(move |_, _| reply(200, padded.clone())).await;
    let error = store(&fake).begin().await.unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 200, .. }),
        "{error}"
    );
    // An error answer that promises 10 MB and holds the connection after 8 KiB: with the 4 KiB
    // error bound it is a status as soon as those bytes arrive; without it the read would wait
    // until the fake ends its hold and then fail as a body cut short (the control timeout, an
    // hour here, is not what ends it). The outcome tells the two apart, so the test measures no
    // time.
    let fake = Fake::start(|_, _| Step::Stream {
        status: 500,
        length: 10_000_000,
        send: vec![b'x'; 8 * 1024],
        hold: true,
    })
    .await;
    let mut tuning = fast();
    tuning.request_timeout = Duration::from_secs(3600);
    let error = store_with(fake.port, &fake.pin, tuning)
        .delete(&ObjectKey::generate().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 500, .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_garbled_answer_is_a_server_error_not_a_panic() {
    for body in ["", "not xml", "<a/>", "<InitiateMultipartUploadResult/>"] {
        let fake = Fake::start(move |_, _| reply(200, body)).await;
        let store = store(&fake);
        let error = store.begin().await.unwrap_err();
        assert!(
            matches!(error, StoreError::Server { status: 200, .. }),
            "{body}: {error}"
        );
    }
    // An upload ID that is not printable ASCII is not taken.
    let fake = Fake::start(|_, _| reply(200, create_xml("has space"))).await;
    store(&fake).begin().await.unwrap_err();
}

// ---------------------------------------------------------------------------------------------
// What a failed answer keeps

/// The code and request ID of a [`StoreError::Server`].
fn answer_of(error: &StoreError) -> (Option<&str>, Option<&str>) {
    match error {
        StoreError::Server {
            code, request_id, ..
        } => (code.as_deref(), request_id.as_deref()),
        other => panic!("not a server error: {other}"),
    }
}

/// What `begin` answers when the object server gives `step`.
async fn begin_error(step: impl Fn() -> Step + Send + Sync + 'static) -> StoreError {
    let fake = Fake::start(move |_, _| step()).await;
    store(&fake).begin().await.unwrap_err()
}

#[tokio::test]
async fn a_failed_answer_keeps_its_code_and_request_id_and_no_other_text() {
    let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>InternalError</Code>\
                <Message>secret key text</Message></Error>";
    let error = begin_error(move || named(500, "18A1B2C3-D4", body)).await;
    assert_eq!(
        answer_of(&error),
        (Some("InternalError"), Some("18A1B2C3-D4"))
    );
    assert_eq!(
        error.to_string(),
        "the object server answered 500 to start an upload \
         (code InternalError, request 18A1B2C3-D4)"
    );
    let debug = format!("{error:?}");
    assert!(!debug.contains("secret key text"), "{debug}");
}

/// Each way the store comes to a server error names the answer that caused it.
#[tokio::test]
async fn every_operation_names_the_answer_it_did_not_accept() {
    let upload = upload();

    // A completion that fails by its status, and one that answers 200 with an error in the body.
    for status in [500, 200] {
        let fake = Fake::start(move |seen, _| match seen.op() {
            "list-parts" => reply(200, parts_xml(&[(1, 3)], None)),
            _ => named(status, "COMPLETE-1", error_body("InternalError")),
        })
        .await;
        let error = store(&fake)
            .complete(&upload, [0; 32], 3)
            .await
            .unwrap_err();
        assert_eq!(
            answer_of(&error),
            (Some("InternalError"), Some("COMPLETE-1")),
            "{status}"
        );
    }

    // A get, by a status and by a 404 that does not say the object is missing.
    for (status, code) in [(500, "InternalError"), (404, "NoSuchBucket")] {
        let fake = Fake::start(move |_, _| named(status, "GET-1", error_body(code))).await;
        let error = store(&fake).get(&upload.key).await.unwrap_err();
        assert_eq!(answer_of(&error), (Some(code), Some("GET-1")), "{status}");
    }

    // A HEAD has no body, and an unreadable success has no error body.
    let fake = Fake::start(|seen, _| match seen.op() {
        "head-object" => named(500, "HEAD-1", error_body("InternalError")),
        _ => reply(404, error_body("NoSuchUpload")),
    })
    .await;
    let error = store(&fake).list_parts(&upload).await.unwrap_err();
    assert_eq!(answer_of(&error), (None, Some("HEAD-1")));
    let error = begin_error(|| named(200, "BEGIN-1", "not xml")).await;
    assert_eq!(answer_of(&error), (None, Some("BEGIN-1")));
}

#[tokio::test]
async fn a_get_whose_error_body_stalls_still_names_the_status_and_the_request() {
    let fake = Fake::start(|_, _| Step::Stalled {
        status: 500,
        request_id: "STALL-1",
    })
    .await;
    let tuning = Tuning {
        request_timeout: Duration::from_millis(200),
        ..fast()
    };
    let store = store_with(fake.port, &fake.pin, tuning);
    let began = std::time::Instant::now();
    let error = store
        .get(&ObjectKey::generate().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 500, .. }),
        "{error}"
    );
    assert_eq!(answer_of(&error), (None, Some("STALL-1")));
    // The stalled read is kept as the cause, so the error tells it from an answer with no code.
    assert!(
        std::error::Error::source(&error).is_some(),
        "the read's timeout is not the cause: {error:?}"
    );
    assert!(began.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn a_code_or_request_id_of_another_form_is_dropped() {
    let longest = "a".repeat(64);
    let too_long = "a".repeat(65);
    let kept = longest.clone();
    let error = begin_error(move || named(500, &kept, error_body(&kept))).await;
    assert_eq!(
        answer_of(&error),
        (Some(longest.as_str()), Some(longest.as_str()))
    );

    for bad in ["", "Has Space", "Code1", "a_b", "a/b", too_long.as_str()] {
        let code = bad.to_owned();
        let error = begin_error(move || named(500, "ID-1", error_body(&code))).await;
        assert_eq!(answer_of(&error), (None, Some("ID-1")), "code {bad:?}");
    }
    for bad in ["", "has space", "a_b", "a/b", "a=b", too_long.as_str()] {
        let id = bad.to_owned();
        let error = begin_error(move || named(500, &id, error_body("InternalError"))).await;
        assert_eq!(
            answer_of(&error),
            (Some("InternalError"), None),
            "id {bad:?}"
        );
    }
}

#[tokio::test]
async fn a_code_is_taken_only_from_an_error_body() {
    for body in [
        "",
        "secret key text",
        "<Code>InternalError</Code>",
        "<Errors><Code>InternalError</Code></Errors>",
        "<Error><Code>InternalError",
    ] {
        let error = begin_error(move || reply(500, body)).await;
        assert_eq!(answer_of(&error), (None, None), "{body:?}");
        assert_eq!(
            error.to_string(),
            "the object server answered 500 to start an upload"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Nothing secret is formatted

#[tokio::test]
async fn errors_hold_no_url_key_upload_id_or_server_text() {
    let fake = Fake::start(|_, _| {
        reply(
            500,
            error_body("SERVER-CODE").replace(
                "SERVER-SAID-THIS",
                "SERVER-SAID-THIS upload-id-1 X-Amz-Signature=abc",
            ),
        )
    })
    .await;
    let creds = credentials();
    let store = store_with_credentials(fake.port, &fake.pin, &creds, fast());
    let up = upload();
    let secret = creds.expose_secret().to_owned();
    let mut errors = vec![store.begin().await.unwrap_err()];
    errors.push(store.list_parts(&up).await.unwrap_err());
    errors.push(store.complete(&up, [0; 32], 1).await.unwrap_err());
    errors.push(store.get(&up.key).await.unwrap_err());
    errors.push(store.delete(&up.key).await.unwrap_err());
    errors.push(store.list_unfinished().await.unwrap_err());
    for error in errors {
        let shown = format!("{error} / {error:?}");
        for forbidden in [
            "SERVER-SAID-THIS",
            "SERVER-CODE",
            "RESOURCE-TEXT",
            "X-Amz",
            "upload-id-1",
            up.key.as_str(),
            "127.0.0.1",
            "http",
            secret.as_str(),
        ] {
            assert!(!shown.contains(forbidden), "{forbidden} in {shown}");
        }
    }
}

#[test]
fn debug_of_a_part_url_an_upload_id_and_the_store_shows_nothing() {
    let store = store_with(1, &any_pin(), fast());
    let up = upload();
    let url = store.presign_part(&up, 1).unwrap();
    for shown in [
        format!("{url:?}"),
        format!("{:?}", up.id),
        format!("{up:?}"),
        format!("{store:?}"),
        format!("{:?}", fast()),
    ] {
        assert!(!shown.contains("X-Amz"), "{shown}");
        assert!(!shown.contains("upload-id-1"), "{shown}");
        assert!(!shown.contains("Signature"), "{shown}");
    }
    assert_eq!(format!("{url:?}"), "PartUrl(..)");
}

// ---------------------------------------------------------------------------------------------
// Part URLs and upload IDs

#[test]
fn a_part_url_is_signed_for_five_minutes_and_binds_the_part_without_io() {
    // Nothing listens on this port: presigning does no I/O.
    let store = store_with(1, &any_pin(), fast());
    let up = upload();
    let url = store.presign_part(&up, 7).unwrap();
    let text = url.expose();
    assert!(
        text.starts_with("https://127.0.0.1:1/nekoguruma/"),
        "{text}"
    );
    assert!(text.contains(up.key.as_str()));
    assert!(text.contains("X-Amz-Expires=300"));
    assert!(text.contains("partNumber=7"));
    assert!(text.contains("uploadId=upload-id-1"));
    assert!(text.contains("X-Amz-Signature="));
    // The part number is covered by the signature: another part has another one.
    let other = store.presign_part(&up, 8).unwrap();
    let signature = |u: &PartUrl| {
        u.expose()
            .split("X-Amz-Signature=")
            .nth(1)
            .unwrap()
            .to_owned()
    };
    assert_ne!(signature(&url), signature(&other));
}

#[test]
fn a_get_url_is_signed_for_a_minute_names_the_key_and_shows_nothing_without_io() {
    // Nothing listens on this port: presigning does no I/O.
    let store = store_with(1, &any_pin(), fast());
    let up = upload();
    let url = store.presign_get(&up.key).unwrap();
    let text = url.expose();
    assert!(
        text.starts_with("https://127.0.0.1:1/nekoguruma/"),
        "{text}"
    );
    assert!(text.contains(up.key.as_str()));
    assert!(text.contains("X-Amz-Expires=60"), "{text}");
    assert_eq!(GET_URL_EXPIRY, Duration::from_secs(60));
    assert!(text.contains("X-Amz-Signature="));
    assert!(!text.contains("uploadId") && !text.contains("partNumber"));
    // The key is covered by the signature.
    let other = store.presign_get(&ObjectKey::generate().unwrap()).unwrap();
    let signature = |u: &GetUrl| {
        u.expose()
            .split("X-Amz-Signature=")
            .nth(1)
            .unwrap()
            .to_owned()
    };
    assert_ne!(signature(&url), signature(&other));
    assert_eq!(format!("{url:?}"), "GetUrl(..)");
}

#[test]
fn part_numbers_outside_1_to_10000_are_refused() {
    let store = store_with(1, &any_pin(), fast());
    let up = upload();
    for bad in [0u16, 10_001, u16::MAX] {
        assert!(matches!(
            store.presign_part(&up, bad),
            Err(StoreError::InvalidPartNumber)
        ));
    }
    for good in [1u16, 2, 9_999, 10_000] {
        assert!(store.presign_part(&up, good).is_ok(), "{good}");
    }
}

#[test]
fn an_upload_id_is_one_to_1024_printable_ascii_characters() {
    UploadId::parse("a").unwrap();
    UploadId::parse(&"x".repeat(1024)).unwrap();
    for bad in ["", "a b", "tab\t", "nul\0", "é", "\n"] {
        assert!(
            matches!(UploadId::parse(bad), Err(StoreError::InvalidUploadId)),
            "{bad:?}"
        );
    }
    UploadId::parse(&"x".repeat(1025)).unwrap_err();
}

// ---------------------------------------------------------------------------------------------
// Listing the parts

#[tokio::test]
async fn parts_are_listed_page_by_page_without_their_tags() {
    let fake = Fake::start(|seen, _| match seen.param("part-number-marker") {
        None => reply(200, parts_xml(&[(1, 10), (2, 10)], Some(2))),
        Some("2") => reply(200, parts_xml(&[(3, 7)], None)),
        Some(_) => reply(500, ""),
    })
    .await;
    let mut tuning = fast();
    tuning.page_size = 2;
    let store = store_with(fake.port, &fake.pin, tuning);
    let parts = store.list_parts(&upload()).await.unwrap();
    assert_eq!(
        parts,
        [
            Part {
                number: 1,
                size: 10
            },
            Part {
                number: 2,
                size: 10
            },
            Part { number: 3, size: 7 }
        ]
    );
    assert_eq!(fake.seen()[0].param("max-parts"), Some("2"));
}

#[tokio::test]
async fn a_listing_that_goes_backwards_repeats_or_overflows_is_parts_changed() {
    let cases: Vec<(&str, String)> = vec![
        ("descending", parts_xml(&[(2, 10), (1, 10)], None)),
        ("duplicate", parts_xml(&[(1, 10), (1, 10)], None)),
        ("number 0", parts_xml(&[(0, 10)], None)),
        ("number 10001", parts_xml(&[(10_001, 10)], None)),
        ("marker does not move", parts_xml(&[], Some(1))),
    ];
    for (name, xml) in cases {
        let fake = Fake::start(move |_, _| reply(200, xml.clone())).await;
        let error = store(&fake).list_parts(&upload()).await.unwrap_err();
        assert!(
            matches!(error, StoreError::PartsChanged { .. }),
            "{name}: {error}"
        );
    }
}

#[tokio::test]
async fn a_gone_upload_is_already_finished_when_the_object_exists_else_not_found() {
    for (head, expected_finished) in [(200u16, true), (404, false)] {
        let fake = Fake::start(move |seen, _| match seen.op() {
            "list-parts" => reply(404, error_body("NoSuchUpload")),
            _ => reply(head, ""),
        })
        .await;
        let error = store(&fake).list_parts(&upload()).await.unwrap_err();
        assert_eq!(
            matches!(error, StoreError::AlreadyFinished),
            expected_finished,
            "{error}"
        );
        assert_eq!(
            matches!(error, StoreError::NotFound),
            !expected_finished,
            "{error}"
        );
        assert_eq!(fake.ops(), ["list-parts", "head-object"]);
    }
    // A 404 that is not a missing upload is not read as one.
    let fake = Fake::start(|_, _| reply(404, error_body("NoSuchBucket"))).await;
    let error = store(&fake).list_parts(&upload()).await.unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 404, .. }),
        "{error}"
    );
}

// ---------------------------------------------------------------------------------------------
// Listing the unfinished uploads

#[tokio::test]
async fn unfinished_uploads_are_listed_with_their_markers_and_foreign_ones_are_counted() {
    let k1 = ObjectKey::generate().unwrap();
    let k2 = ObjectKey::generate().unwrap();
    let (k1t, k2t) = (k1.to_string(), k2.to_string());
    let fake = Fake::start({
        let (k1t, k2t) = (k1t.clone(), k2t.clone());
        move |seen, _| match seen.param("key-marker") {
            None => reply(
                200,
                uploads_xml(
                    &[(&k1t, "id-1"), ("someone-elses-key", "id-x")],
                    Some((&k1t, "id-1")),
                ),
            ),
            Some(marker) if marker == k1t => {
                assert_eq!(seen.param("upload-id-marker"), Some("id-1"));
                reply(200, uploads_xml(&[(&k2t, "id-2"), (&k2t, "bad id")], None))
            }
            Some(_) => reply(500, ""),
        }
    })
    .await;
    let listed = store(&fake).list_unfinished().await.unwrap();
    assert_eq!(listed.skipped, 2);
    let keys: Vec<&ObjectKey> = listed.uploads.iter().map(|u| &u.key).collect();
    assert_eq!(keys, [&k1, &k2]);
    assert_eq!(listed.uploads[0].id.expose(), "id-1");
    assert!(listed.uploads[0].initiated > std::time::UNIX_EPOCH);
    // The signed query is sorted by name: the object server verifies it that way.
    let first = &fake.seen()[0];
    assert_eq!(first.params(), ["max-uploads=1000", "uploads="]);
    let second = &fake.seen()[1];
    assert_eq!(
        second.params(),
        [
            format!("key-marker={k1t}"),
            "max-uploads=1000".to_owned(),
            "upload-id-marker=id-1".to_owned(),
            "uploads=".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_listing_that_does_not_advance_or_never_ends_is_a_server_error() {
    let key = ObjectKey::generate().unwrap().to_string();
    let k = key.clone();
    let stuck = Fake::start(move |_, _| reply(200, uploads_xml(&[], Some((&k, "id"))))).await;
    let error = store(&stuck).list_unfinished().await.unwrap_err();
    assert!(matches!(error, StoreError::Server { .. }), "{error}");
    // A truncated page with no marker cannot be continued.
    let no_marker = Fake::start(|_, _| {
        reply(
            200,
            uploads_xml(&[], Some(("", ""))).replace("<NextKeyMarker></NextKeyMarker>", ""),
        )
    })
    .await;
    store(&no_marker).list_unfinished().await.unwrap_err();
}

// ---------------------------------------------------------------------------------------------
// Complete

/// A fake that holds `parts` for the upload and the object `content` once completed.
fn object_fake(
    parts: Vec<(u16, u64)>,
    content: Vec<u8>,
) -> impl Fn(&Seen, usize) -> Step + Send + Sync + 'static {
    move |seen, _| match seen.op() {
        "list-parts" => reply(200, parts_xml(&parts, None)),
        "complete" => reply(200, complete_xml()),
        "get-object" => reply(200, content.clone()),
        "list-uploads" => reply(200, empty_uploads()),
        _ => reply(204, ""),
    }
}

#[tokio::test]
async fn complete_checks_lists_completes_and_reads_back() {
    let content = b"0123456789abc".to_vec();
    let fake = Fake::start(object_fake(vec![(1, 10), (2, 3)], content.clone())).await;
    store(&fake)
        .complete(&upload(), digest(&content), 13)
        .await
        .unwrap();
    assert_eq!(fake.ops(), ["list-parts", "complete", "get-object"]);
    // The completion names the parts in order with the tags the listing gave, numbered by position.
    let body = String::from_utf8(fake.seen()[1].body.clone()).unwrap();
    let first = body.find("etag-1").expect("tag 1");
    let second = body.find("etag-2").expect("tag 2");
    assert!(first < second, "{body}");
    assert_eq!(
        fake.seen()[1].header("content-length"),
        Some(body.len().to_string().as_str())
    );
}

#[tokio::test]
async fn complete_refuses_what_the_store_checks_itself_and_never_sends_the_completion() {
    // (name, parts the object server lists, length asked for, expected)
    type Check = fn(&StoreError) -> bool;
    type Case = (&'static str, Vec<(u16, u64)>, u64, Check);
    let cases: Vec<Case> = vec![
        ("no parts", vec![], 0, |e| matches!(e, StoreError::NoParts)),
        ("starts at 2", vec![(2, 10)], 10, |e| {
            matches!(e, StoreError::MissingPart { part: 1 })
        }),
        ("gap", vec![(1, 10), (3, 10)], 20, |e| {
            matches!(e, StoreError::MissingPart { part: 2 })
        }),
        ("small and not last", vec![(1, 9), (2, 10)], 19, |e| {
            matches!(e, StoreError::PartTooSmall { part: 1 })
        }),
        ("sum is not the length", vec![(1, 10), (2, 10)], 21, |e| {
            matches!(e, StoreError::PartsLengthMismatch { stored: 20 })
        }),
        (
            "over the object limit",
            vec![(1, 600), (2, 600)],
            1200,
            |e| matches!(e, StoreError::ObjectTooLarge),
        ),
    ];
    for (name, parts, length, expected) in cases {
        let fake = Fake::start(object_fake(parts, Vec::new())).await;
        let error = store(&fake)
            .complete(&upload(), [0; 32], length)
            .await
            .unwrap_err();
        assert!(expected(&error), "{name}: {error}");
        assert_eq!(fake.ops(), ["list-parts"], "{name}");
    }
}

#[tokio::test]
async fn the_last_part_may_be_small_and_one_empty_part_is_an_empty_object() {
    let fake = Fake::start(object_fake(vec![(1, 10), (2, 1)], vec![7; 11])).await;
    store(&fake)
        .complete(&upload(), digest(&[7; 11]), 11)
        .await
        .unwrap();
    let fake = Fake::start(object_fake(vec![(1, 0)], Vec::new())).await;
    store(&fake)
        .complete(&upload(), digest(b""), 0)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_hash_mismatch_deletes_the_object_and_is_answered_once_it_is_gone() {
    let content = b"0123456789abc".to_vec();
    let fake = Fake::start(object_fake(vec![(1, 10), (2, 3)], content)).await;
    let up = upload();
    let error = store(&fake)
        .complete(&up, digest(b"something else"), 13)
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::HashMismatch), "{error}");
    assert_eq!(
        fake.ops(),
        [
            "list-parts",
            "complete",
            "get-object",
            "list-uploads",
            "delete-object"
        ]
    );
}

#[tokio::test]
async fn a_failed_delete_after_a_mismatch_is_answered_instead_of_the_mismatch() {
    let content = b"0123456789abc".to_vec();
    let inner = object_fake(vec![(1, 10), (2, 3)], content);
    let fake = Fake::start(move |seen, index| match seen.op() {
        "delete-object" => reply(500, ""),
        _ => inner(seen, index),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), digest(b"something else"), 13)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 500, .. }),
        "the object is not gone, so it is not a mismatch: {error}"
    );
}

#[tokio::test]
async fn an_object_of_another_length_is_a_length_mismatch_and_is_deleted() {
    // The listing adds up to 13, the object server reads back 12.
    let fake = Fake::start(object_fake(vec![(1, 10), (2, 3)], b"0123456789ab".to_vec())).await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 13)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::LengthMismatch { stored: 12 }),
        "{error}"
    );
    assert!(fake.ops().contains(&"delete-object"));
    // A body longer than the length is cut at the length and mismatches too.
    let fake = Fake::start(object_fake(vec![(1, 3)], b"abcdef".to_vec())).await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 3)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::LengthMismatch { .. }),
        "{error}"
    );
    assert!(fake.ops().contains(&"delete-object"));
}

#[tokio::test]
async fn a_retry_after_a_completed_upload_reads_the_object_back_again() {
    let content = b"hello".to_vec();
    let object = content.clone();
    let fake = Fake::start(move |seen, _| match seen.op() {
        "list-parts" => reply(404, error_body("NoSuchUpload")),
        "head-object" => reply(200, ""),
        "get-object" => reply(200, object.clone()),
        "list-uploads" => reply(200, empty_uploads()),
        _ => reply(204, ""),
    })
    .await;
    store(&fake)
        .complete(&upload(), digest(&content), 5)
        .await
        .unwrap();
    assert_eq!(fake.ops(), ["list-parts", "head-object", "get-object"]);
    // The same retry with another digest finds a different object: it is deleted.
    let error = store(&fake)
        .complete(&upload(), digest(b"other"), 5)
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::HashMismatch), "{error}");
}

#[tokio::test]
async fn a_completion_of_an_upload_that_never_was_is_not_found() {
    let fake = Fake::start(|seen, _| match seen.op() {
        "list-parts" => reply(404, error_body("NoSuchUpload")),
        _ => reply(404, ""),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 5)
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::NotFound), "{error}");
}

/// An S3 error body with the code `InternalError`, as the object server answers a failure of its
/// own.
fn internal_error() -> Vec<u8> {
    error_body("InternalError").into_bytes()
}

#[tokio::test]
async fn a_completion_answered_internal_error_is_tried_again_from_the_listing() {
    let content = b"0123456789abc".to_vec();
    let inner = object_fake(vec![(1, 10), (2, 3)], content.clone());
    let completions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_completions = Arc::clone(&completions);
    let fake = Fake::start(move |seen, index| match seen.op() {
        "complete" if seen_completions.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 => {
            reply(500, internal_error())
        }
        _ => inner(seen, index),
    })
    .await;
    store(&fake)
        .complete(&upload(), digest(&content), 13)
        .await
        .unwrap();
    assert_eq!(
        fake.ops(),
        [
            "list-parts",
            "complete",
            "list-parts",
            "complete",
            "list-parts",
            "complete",
            "get-object"
        ]
    );
}

#[tokio::test]
async fn a_completion_that_lands_before_its_internal_error_is_read_back_on_the_retry() {
    // The first completion's answer is a 500, yet the object is there: the retry's listing finds
    // the upload gone and reads the object back.
    let content = b"hello".to_vec();
    let object = content.clone();
    let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_listings = Arc::clone(&listings);
    let fake = Fake::start(move |seen, _| match seen.op() {
        "list-parts" if seen_listings.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => {
            reply(200, parts_xml(&[(1, 5)], None))
        }
        "list-parts" => reply(404, error_body("NoSuchUpload")),
        "complete" => reply(500, internal_error()),
        "head-object" => reply(200, ""),
        "get-object" => reply(200, object.clone()),
        _ => reply(204, ""),
    })
    .await;
    store(&fake)
        .complete(&upload(), digest(&content), 5)
        .await
        .unwrap();
    assert_eq!(
        fake.ops(),
        [
            "list-parts",
            "complete",
            "list-parts",
            "head-object",
            "get-object"
        ]
    );
}

#[tokio::test]
async fn a_third_internal_error_is_the_answer_and_other_errors_are_not_retried() {
    let fake = Fake::start(|seen, _| match seen.op() {
        "list-parts" => reply(200, parts_xml(&[(1, 5)], None)),
        "complete" => reply(500, internal_error()),
        _ => reply(204, ""),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 5)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, StoreError::Server { status: 500, code: Some(code), .. } if code == "InternalError"),
        "{error}"
    );
    assert_eq!(
        fake.ops(),
        [
            "list-parts",
            "complete",
            "list-parts",
            "complete",
            "list-parts",
            "complete"
        ]
    );
    // (status, body) answers to the completion that are not a 500 `InternalError`: one attempt.
    let others: Vec<(u16, Vec<u8>)> = vec![
        (500, error_body("SlowDown").into_bytes()),
        (500, Vec::new()),
        (503, internal_error()),
        (200, internal_error()),
    ];
    for (status, body) in others {
        let answer = body.clone();
        let fake = Fake::start(move |seen, _| match seen.op() {
            "list-parts" => reply(200, parts_xml(&[(1, 5)], None)),
            "complete" => reply(status, answer.clone()),
            _ => reply(204, ""),
        })
        .await;
        store(&fake)
            .complete(&upload(), [0; 32], 5)
            .await
            .unwrap_err();
        assert_eq!(fake.ops(), ["list-parts", "complete"], "{status}");
    }
}

#[tokio::test]
async fn a_repeated_completion_waits_its_pauses() {
    let content = b"hello".to_vec();
    let inner = object_fake(vec![(1, 5)], content.clone());
    let completions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_completions = Arc::clone(&completions);
    let fake = Fake::start(move |seen, index| match seen.op() {
        "complete" if seen_completions.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 => {
            reply(500, internal_error())
        }
        _ => inner(seen, index),
    })
    .await;
    let tuning = Tuning {
        complete_retry_delays: vec![Duration::from_millis(60), Duration::from_millis(60)],
        ..fast()
    };
    let started = std::time::Instant::now();
    store_with(fake.port, &fake.pin, tuning)
        .complete(&upload(), digest(&content), 5)
        .await
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(120),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_repeat_that_finds_the_upload_changed_or_gone_answers_as_a_first_attempt_would() {
    // The repeat's listing is missing the part the first one had.
    let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_listings = Arc::clone(&listings);
    let fake = Fake::start(move |seen, _| match seen.op() {
        "list-parts" if seen_listings.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => {
            reply(200, parts_xml(&[(1, 10), (2, 3)], None))
        }
        "list-parts" => reply(200, parts_xml(&[(2, 3)], None)),
        "complete" => reply(500, internal_error()),
        _ => reply(204, ""),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 13)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::MissingPart { part: 1 }),
        "{error}"
    );
    assert_eq!(fake.ops(), ["list-parts", "complete", "list-parts"]);
    // The repeated completion finds the upload gone and no object: not found.
    let completions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_completions = Arc::clone(&completions);
    let fake = Fake::start(move |seen, _| match seen.op() {
        "list-parts" => reply(200, parts_xml(&[(1, 5)], None)),
        "complete" if seen_completions.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => {
            reply(500, internal_error())
        }
        "complete" => reply(404, error_body("NoSuchUpload")),
        _ => reply(404, ""),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 5)
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::NotFound), "{error}");
    assert_eq!(
        fake.ops(),
        [
            "list-parts",
            "complete",
            "list-parts",
            "complete",
            "head-object"
        ]
    );
}

#[tokio::test]
async fn an_internal_error_of_another_step_is_not_repeated() {
    for failing in ["list-parts", "get-object"] {
        let inner = object_fake(vec![(1, 5)], b"hello".to_vec());
        let fake = Fake::start(move |seen, index| {
            if seen.op() == failing {
                reply(500, internal_error())
            } else {
                inner(seen, index)
            }
        })
        .await;
        store(&fake)
            .complete(&upload(), digest(b"hello"), 5)
            .await
            .unwrap_err();
        let ops = fake.ops();
        assert_eq!(
            ops.iter().filter(|op| **op == failing).count(),
            1,
            "{failing}: {ops:?}"
        );
    }
}

#[tokio::test]
async fn a_completion_that_loses_the_upload_to_a_race_reads_the_object_if_it_is_there() {
    let content = b"hi".to_vec();
    let object = content.clone();
    let fake = Fake::start(move |seen, _| match seen.op() {
        "list-parts" => reply(200, parts_xml(&[(1, 2)], None)),
        "complete" => reply(404, error_body("NoSuchUpload")),
        "head-object" => reply(200, ""),
        _ => reply(200, object.clone()),
    })
    .await;
    store(&fake)
        .complete(&upload(), digest(&content), 2)
        .await
        .unwrap();
    assert_eq!(
        fake.ops(),
        ["list-parts", "complete", "head-object", "get-object"]
    );
}

#[tokio::test]
async fn the_object_servers_own_complaints_about_the_parts_are_parts_changed() {
    for (status, body) in [
        (400u16, error_body("InvalidPart")),
        (400, error_body("InvalidPartOrder")),
        (200, error_body("InvalidPart")),
    ] {
        let fake = Fake::start(move |seen, _| match seen.op() {
            "list-parts" => reply(200, parts_xml(&[(1, 2)], None)),
            _ => reply(status, body.clone()),
        })
        .await;
        let error = store(&fake)
            .complete(&upload(), [0; 32], 2)
            .await
            .unwrap_err();
        assert!(
            matches!(error, StoreError::PartsChanged { .. }),
            "{status}: {error}"
        );
    }
    // An error the store does not know is a status, and a 200 with no result is one too.
    let fake = Fake::start(|seen, _| match seen.op() {
        "list-parts" => reply(200, parts_xml(&[(1, 2)], None)),
        _ => reply(200, error_body("InternalError")),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 2)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 200, .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_read_back_that_is_cut_is_an_io_error_and_deletes_nothing() {
    let inner = object_fake(vec![(1, 10)], Vec::new());
    let fake = Fake::start(move |seen, index| match seen.op() {
        "get-object" => Step::Stream {
            status: 200,
            length: 10,
            send: b"abc".to_vec(),
            hold: false,
        },
        _ => inner(seen, index),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 10)
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::Io { .. }), "{error}");
    assert!(!fake.ops().contains(&"delete-object"));
    assert!(!fake.ops().contains(&"list-uploads"));
}

#[tokio::test]
async fn a_read_back_that_stalls_is_cut_by_the_idle_timeout() {
    let inner = object_fake(vec![(1, 10)], Vec::new());
    let fake = Fake::start(move |seen, index| match seen.op() {
        "get-object" => Step::Stream {
            status: 200,
            length: 10,
            send: b"abc".to_vec(),
            hold: true,
        },
        _ => inner(seen, index),
    })
    .await;
    let began = std::time::Instant::now();
    let error = store(&fake)
        .complete(&upload(), [0; 32], 10)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            StoreError::Io {
                kind: ErrorKind::TimedOut,
                ..
            }
        ),
        "{error}"
    );
    assert!(began.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn a_completion_over_ten_thousand_parts_is_never_built() {
    // The listing guard stops at 10000 parts, before rusty-s3's body would panic past u16::MAX.
    let many: Vec<(u16, u64)> = (1..=10_000u16).map(|n| (n, 10)).collect();
    let fake = Fake::start(move |_, _| reply(200, parts_xml(&many, Some(10_000)))).await;
    let mut tuning = fast();
    tuning.max_xml_bytes = 4 * 1024 * 1024;
    let error = store_with(fake.port, &fake.pin, tuning)
        .complete(&upload(), [0; 32], 1)
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::PartsChanged { .. }), "{error}");
}

// ---------------------------------------------------------------------------------------------
// The key lock

#[tokio::test]
async fn two_completions_of_one_key_run_one_after_the_other() {
    let gate = Arc::new(Semaphore::new(0));
    let g = Arc::clone(&gate);
    let content = b"hello".to_vec();
    let inner = object_fake(vec![(1, 5)], content.clone());
    let fake = Arc::new(
        Fake::start(move |seen, index| match seen.op() {
            "list-parts" => Step::After(Arc::clone(&g), Box::new(inner(seen, index))),
            _ => inner(seen, index),
        })
        .await,
    );
    let store = Arc::new(store(&fake));
    let up = Arc::new(upload());
    let run = |store: Arc<S3Store>, up: Arc<Upload>, sha: [u8; 32]| {
        tokio::spawn(async move { store.complete(&up, sha, 5).await })
    };
    let first = run(Arc::clone(&store), Arc::clone(&up), digest(&content));
    let second = run(Arc::clone(&store), Arc::clone(&up), digest(&content));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let listings = fake.ops().iter().filter(|op| **op == "list-parts").count();
    assert_eq!(listings, 1, "the second completion must wait for the first");
    gate.add_permits(2);
    first.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(
        fake.ops().iter().filter(|op| **op == "list-parts").count(),
        2
    );
}

#[tokio::test]
async fn a_delete_waits_for_a_completion_of_the_same_key_but_not_of_another() {
    let gate = Arc::new(Semaphore::new(0));
    let g = Arc::clone(&gate);
    let content = b"hello".to_vec();
    let inner = object_fake(vec![(1, 5)], content.clone());
    let fake = Arc::new(
        Fake::start(move |seen, index| match seen.op() {
            "list-parts" => Step::After(Arc::clone(&g), Box::new(inner(seen, index))),
            _ => inner(seen, index),
        })
        .await,
    );
    let store = Arc::new(store(&fake));
    let up = Arc::new(upload());
    let completing = {
        let (store, up) = (Arc::clone(&store), Arc::clone(&up));
        let sha = digest(&content);
        tokio::spawn(async move { store.complete(&up, sha, 5).await })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    let same = {
        let (store, up) = (Arc::clone(&store), Arc::clone(&up));
        tokio::spawn(async move { store.delete(&up.key).await })
    };
    // Another key is not held up.
    store.delete(&ObjectKey::generate().unwrap()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let deletes_of_same = fake
        .seen()
        .iter()
        .filter(|s| s.op() == "delete-object" && s.path().ends_with(up.key.as_str()))
        .count();
    assert_eq!(deletes_of_same, 0, "the delete of the held key must wait");
    gate.add_permits(1);
    completing.await.unwrap().unwrap();
    same.await.unwrap().unwrap();
}

// ---------------------------------------------------------------------------------------------
// Get

#[tokio::test]
async fn get_streams_the_object_and_names_its_length() {
    let fake = Fake::start(|_, _| reply(200, b"some bytes".to_vec())).await;
    let key = ObjectKey::generate().unwrap();
    let body = store(&fake).get(&key).await.unwrap();
    assert_eq!(body.length, 10);
    assert_eq!(read_all(body).await.unwrap(), b"some bytes");
    assert_eq!(fake.ops(), ["get-object"]);
}

#[tokio::test]
async fn get_maps_the_status() {
    let key = ObjectKey::generate().unwrap();
    for (status, expected) in [
        (404u16, "not found"),
        (403, "refused"),
        (500, "server"),
        (206, "server"),
    ] {
        let fake = Fake::start(move |_, _| reply(status, error_body("NoSuchKey"))).await;
        let error = store(&fake).get(&key).await.unwrap_err();
        let kind = match error {
            StoreError::NotFound => "not found",
            StoreError::Refused { .. } => "refused",
            StoreError::Server { .. } => "server",
            ref other => panic!("{other}"),
        };
        assert_eq!(kind, expected, "{status}");
    }
}

#[tokio::test]
async fn a_get_body_that_stalls_fails_with_a_timeout_and_one_that_is_cut_fails_too() {
    let key = ObjectKey::generate().unwrap();
    let stalled = Fake::start(|_, _| Step::Stream {
        status: 200,
        length: 10,
        send: b"abc".to_vec(),
        hold: true,
    })
    .await;
    let body = store(&stalled).get(&key).await.unwrap();
    let error = read_all(body).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    let cut = Fake::start(|_, _| Step::Stream {
        status: 200,
        length: 10,
        send: b"abc".to_vec(),
        hold: false,
    })
    .await;
    let body = store(&cut).get(&key).await.unwrap();
    read_all(body).await.unwrap_err();
}

#[tokio::test]
async fn a_slow_get_body_that_keeps_progressing_has_no_total_bound() {
    // Three chunks 600 ms apart with a 1 s idle timeout: 1.2 s in all, which passes.
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = Peer::new();
    let pin = peer.pin;
    let task = tokio::spawn(async move {
        let mut stream = peer.accept(&listener).await;
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        stream
            .write_all(b"HTTP/1.1 200 X\r\ncontent-length: 6\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        for chunk in [b"ab", b"cd", b"ef"] {
            stream.write_all(chunk).await.unwrap();
            stream.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    });
    let mut tuning = fast();
    tuning.read_idle_timeout = Duration::from_secs(1);
    let store = store_with(port, &pin, tuning);
    let body = store.get(&ObjectKey::generate().unwrap()).await.unwrap();
    assert_eq!(read_all(body).await.unwrap(), b"abcdef");
    task.abort();
}

#[tokio::test]
async fn the_time_a_reader_takes_between_reads_is_not_a_stalled_get_body() {
    // Under a 3 s idle timeout the reader pauses for 4 s, past it, and only then does the server
    // send the rest, 500 ms after the reader says it reads again. A loaded machine lengthens the
    // pause, which counts for nothing; the wait that is timed has 2.5 s to spare. The 500 ms make
    // the reader find nothing there when it first looks, which is when it judges the timeout.
    let (resumed, resume) = tokio::sync::oneshot::channel::<()>();
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = Peer::new();
    let pin = peer.pin;
    let task = tokio::spawn(async move {
        let mut stream = peer.accept(&listener).await;
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        stream
            .write_all(b"HTTP/1.1 200 X\r\ncontent-length: 4\r\nconnection: close\r\n\r\nab")
            .await
            .unwrap();
        stream.flush().await.unwrap();
        resume.await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        stream.write_all(b"cd").await.unwrap();
        stream.flush().await.unwrap();
    });
    let mut tuning = fast();
    tuning.read_idle_timeout = Duration::from_secs(3);
    let store = store_with(port, &pin, tuning);
    let mut body = store.get(&ObjectKey::generate().unwrap()).await.unwrap();
    let mut first = [0u8; 2];
    body.reader.read_exact(&mut first).await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    resumed.send(()).unwrap();
    let mut rest = Vec::new();
    body.reader.read_to_end(&mut rest).await.unwrap();
    assert_eq!((&first, rest.as_slice()), (b"ab", b"cd".as_slice()));
    task.abort();
}

#[tokio::test]
async fn a_get_answer_with_no_length_is_refused() {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = Peer::new();
    let pin = peer.pin;
    let task = tokio::spawn(async move {
        let mut stream = peer.accept(&listener).await;
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        // No length: the body ends with the connection.
        stream
            .write_all(b"HTTP/1.1 200 X\r\nconnection: close\r\n\r\nabc")
            .await
            .unwrap();
    });
    let error = store_with(port, &pin, fast())
        .get(&ObjectKey::generate().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 200, .. }),
        "{error}"
    );
    task.abort();
}

// ---------------------------------------------------------------------------------------------
// Delete

#[tokio::test]
async fn delete_lists_aborts_the_exact_key_then_lists_again_then_deletes_the_object() {
    let key = ObjectKey::generate().unwrap();
    let other = ObjectKey::generate().unwrap();
    let (kt, ot) = (key.to_string(), other.to_string());
    let fake = Fake::start({
        let (kt, ot) = (kt.clone(), ot.clone());
        move |seen, index| match seen.op() {
            // The first listing holds two uploads of the key and one of another key, the second
            // nothing.
            "list-uploads" if index == 0 => reply(
                200,
                uploads_xml(&[(&kt, "id-a"), (&kt, "id-b"), (&ot, "id-c")], None),
            ),
            "list-uploads" => reply(200, empty_uploads()),
            _ => reply(204, ""),
        }
    })
    .await;
    store(&fake).delete(&key).await.unwrap();
    assert_eq!(
        fake.ops(),
        [
            "list-uploads",
            "abort",
            "abort",
            "list-uploads",
            "delete-object"
        ]
    );
    let seen = fake.seen();
    assert_eq!(seen[0].param("prefix"), Some(kt.as_str()));
    let aborted: Vec<&str> = seen
        .iter()
        .filter(|s| s.op() == "abort")
        .filter_map(|s| s.param("uploadId"))
        .collect();
    assert_eq!(aborted, ["id-a", "id-b"]);
    assert!(
        seen.iter()
            .filter(|s| s.op() == "abort")
            .all(|s| s.path().ends_with(&kt))
    );
    assert!(seen[4].path().ends_with(&kt));
}

#[tokio::test]
async fn delete_gives_up_listing_after_three_rounds_and_still_deletes_the_object() {
    let key = ObjectKey::generate().unwrap();
    let kt = key.to_string();
    let fake = Fake::start({
        let kt = kt.clone();
        move |seen, _| match seen.op() {
            "list-uploads" => reply(200, uploads_xml(&[(&kt, "id-a")], None)),
            _ => reply(204, ""),
        }
    })
    .await;
    store(&fake).delete(&key).await.unwrap();
    assert_eq!(
        fake.ops(),
        [
            "list-uploads",
            "abort",
            "list-uploads",
            "abort",
            "list-uploads",
            "abort",
            "delete-object"
        ]
    );
}

#[tokio::test]
async fn deleting_nothing_succeeds_and_a_gone_upload_or_object_is_no_error() {
    let key = ObjectKey::generate().unwrap();
    let kt = key.to_string();
    let fake = Fake::start(|seen, _| match seen.op() {
        "list-uploads" => reply(200, empty_uploads()),
        _ => reply(204, ""),
    })
    .await;
    store(&fake).delete(&key).await.unwrap();
    assert_eq!(fake.ops(), ["list-uploads", "delete-object"]);
    // The upload is aborted by someone else between the listing and the abort; the object is 404.
    let fake = Fake::start({
        let kt = kt.clone();
        move |seen, index| match seen.op() {
            "list-uploads" if index == 0 => reply(200, uploads_xml(&[(&kt, "id-a")], None)),
            "list-uploads" => reply(200, empty_uploads()),
            "abort" => reply(404, error_body("NoSuchUpload")),
            _ => reply(404, error_body("NoSuchKey")),
        }
    })
    .await;
    store(&fake).delete(&key).await.unwrap();
}

#[tokio::test]
async fn a_failed_abort_keeps_the_object_and_is_answered() {
    let key = ObjectKey::generate().unwrap();
    let kt = key.to_string();
    let fake = Fake::start(move |seen, _| match seen.op() {
        "list-uploads" => reply(200, uploads_xml(&[(&kt, "id-a")], None)),
        _ => reply(500, ""),
    })
    .await;
    let error = store(&fake).delete(&key).await.unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 500, .. }),
        "{error}"
    );
    assert!(!fake.ops().contains(&"delete-object"));
}

#[tokio::test]
async fn a_404_is_gone_only_with_the_code_that_says_so() {
    let key = ObjectKey::generate().unwrap();
    let kt = key.to_string();
    // get
    let fake = Fake::start(|_, _| reply(404, error_body("NoSuchBucket"))).await;
    let error = store(&fake).get(&key).await.unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 404, .. }),
        "{error}"
    );
    // delete of the object
    let fake = Fake::start(|seen, _| match seen.op() {
        "list-uploads" => reply(200, empty_uploads()),
        _ => reply(404, error_body("NoSuchBucket")),
    })
    .await;
    let error = store(&fake).delete(&key).await.unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 404, .. }),
        "{error}"
    );
    // abort
    let fake = Fake::start(move |seen, _| match seen.op() {
        "list-uploads" => reply(200, uploads_xml(&[(&kt, "id-a")], None)),
        _ => reply(404, error_body("NoSuchBucket")),
    })
    .await;
    let error = store(&fake).delete(&key).await.unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 404, .. }),
        "{error}"
    );
    assert!(!fake.ops().contains(&"delete-object"));
    // complete
    let fake = Fake::start(|seen, _| match seen.op() {
        "list-parts" => reply(200, parts_xml(&[(1, 2)], None)),
        _ => reply(404, error_body("NoSuchBucket")),
    })
    .await;
    let error = store(&fake)
        .complete(&upload(), [0; 32], 2)
        .await
        .unwrap_err();
    assert!(
        matches!(error, StoreError::Server { status: 404, .. }),
        "{error}"
    );
}

#[tokio::test]
async fn an_upload_of_the_key_is_aborted_whatever_its_start_time_reads_as() {
    let key = ObjectKey::generate().unwrap();
    let kt = key.to_string();
    let listing =
        uploads_xml(&[(&kt, "id-a")], None).replace("2026-11-18T10:00:00.000Z", "not a time");
    let fake = Fake::start({
        let listing = listing.clone();
        move |seen, index| match seen.op() {
            "list-uploads" if index == 0 => reply(200, listing.clone()),
            "list-uploads" => reply(200, empty_uploads()),
            _ => reply(204, ""),
        }
    })
    .await;
    store(&fake).delete(&key).await.unwrap();
    assert_eq!(
        fake.ops(),
        ["list-uploads", "abort", "list-uploads", "delete-object"]
    );
    // The unfinished listing counts it as skipped: its time is unknown.
    let fake = Fake::start(move |_, _| reply(200, listing.clone())).await;
    let listed = store(&fake).list_unfinished().await.unwrap();
    assert_eq!((listed.uploads.len(), listed.skipped), (0, 1));
}

#[tokio::test]
async fn put_part_sends_the_bytes_as_a_signed_put_of_that_part() {
    let fake = Fake::start(|_, _| reply(200, "")).await;
    let upload = upload();
    let bytes = b"0123456789abcdef".to_vec();
    store(&fake)
        .put_part(&upload, 3, bytes.clone())
        .await
        .unwrap();
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    let seen = &seen[0];
    assert_eq!(seen.op(), "upload-part");
    assert!(seen.path().ends_with(upload.key.as_str()));
    assert_eq!(seen.param("partNumber"), Some("3"));
    assert_eq!(seen.param("uploadId"), Some("upload-id-1"));
    assert!(seen.has_param("X-Amz-Signature"));
    assert_eq!(seen.header("content-length"), Some("16"));
    assert_eq!(seen.body, bytes);
    assert_eq!(seen.header("connection"), Some("close"));
}

#[tokio::test]
async fn put_part_sends_an_empty_part_with_a_length_of_zero() {
    let fake = Fake::start(|_, _| reply(200, "")).await;
    store(&fake)
        .put_part(&upload(), 1, Vec::new())
        .await
        .unwrap();
    let seen = &fake.seen()[0];
    assert_eq!(seen.header("content-length"), Some("0"));
    assert!(seen.body.is_empty());
}

#[tokio::test]
async fn put_part_refuses_a_part_number_or_a_size_before_any_request() {
    let fake = Fake::start(|_, _| reply(200, "")).await;
    let store = store(&fake);
    for part in [0, MAX_PARTS + 1] {
        let error = store.put_part(&upload(), part, vec![1]).await.unwrap_err();
        assert!(matches!(error, StoreError::InvalidPartNumber), "{error}");
    }
    store.put_part(&upload(), MAX_PARTS, vec![1]).await.unwrap();
    // The fast tuning's object limit is 1000 bytes.
    let error = store
        .put_part(&upload(), 1, vec![0; 1001])
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::ObjectTooLarge), "{error}");
    store.put_part(&upload(), 1, vec![0; 1000]).await.unwrap();
    assert_eq!(
        fake.seen().len(),
        2,
        "only the two accepted parts were sent"
    );
}

#[tokio::test]
async fn put_part_maps_the_answer_and_leaks_nothing() {
    let upload = upload();
    for (status, body, expected) in [
        (403, error_body("AccessDenied"), "refused"),
        (401, String::new(), "refused"),
        (404, error_body("NoSuchUpload"), "not found"),
        (404, error_body("NoSuchBucket"), "server"),
        (500, error_body("InternalError"), "server"),
        (204, String::new(), "server"),
    ] {
        let fake = Fake::start(move |_, _| reply(status, body.clone())).await;
        let error = store(&fake)
            .put_part(&upload, 1, vec![1, 2, 3])
            .await
            .unwrap_err();
        let kind = match &error {
            StoreError::Refused { .. } => "refused",
            StoreError::NotFound => "not found",
            StoreError::Server { .. } => "server",
            other => panic!("{status}: {other}"),
        };
        assert_eq!(kind, expected, "{status}");
        let text = format!("{error} {error:?}");
        for secret in [
            "SERVER-SAID-THIS",
            "RESOURCE-TEXT",
            upload.key.as_str(),
            upload.id.expose(),
        ] {
            assert!(!text.contains(secret), "{status}: {text}");
        }
    }
}

#[tokio::test]
async fn put_part_is_bounded_by_the_request_timeout() {
    let fake = Fake::start(|_, _| Step::Hang).await;
    let tuning = Tuning {
        request_timeout: Duration::from_millis(200),
        ..fast()
    };
    let error = store_with(fake.port, &fake.pin, tuning)
        .put_part(&upload(), 1, vec![1])
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            StoreError::Io {
                kind: ErrorKind::TimedOut,
                ..
            }
        ),
        "{error}"
    );
}

// ---------------------------------------------------------------------------------------------
// TLS: the pinned certificate (ADR-505)

/// The peers a store must not talk to, each with the pin of the real certificate: one that
/// presents another certificate, one that presents the real certificate without its key and one
/// that does not speak TLS.
async fn impostors() -> Vec<(&'static str, Fake)> {
    let real = Identity::generate(Key::P256);
    let pin = CertPin::of_certificate(real.certificate());
    let other = Identity::generate(Key::P256);
    let answer = |_: &Seen, _: usize| reply(200, "");
    vec![
        (
            "another certificate",
            Fake::serving(Acceptor::new(&other), pin, answer).await,
        ),
        (
            "the certificate without its key",
            Fake::serving(
                Acceptor::presenting(&[real.certificate()], &other),
                pin,
                answer,
            )
            .await,
        ),
        ("plain HTTP", Fake::plain(pin).await),
    ]
}

/// What an impostor may have seen: no request, and nothing a request holds (the signed URL's
/// path, query or credential, a method, a header).
fn assert_nothing_sent(what: &str, fake: &Fake) {
    assert!(fake.seen().is_empty(), "{what}: a request reached the peer");
    let raw = fake.raw_text();
    for word in [
        "nekoguruma",
        "X-Amz",
        "Signature",
        "HTTP/1.1",
        "PUT ",
        "GET ",
        "HEAD ",
    ] {
        assert!(!raw.contains(word), "{what}: the peer read {word:?}");
    }
}

#[tokio::test]
async fn open_against_an_impostor_is_untrusted_after_the_retries_and_sends_nothing() {
    for (what, fake) in impostors().await {
        let mut tuning = fast();
        tuning.ready_timeout = Duration::from_millis(300);
        let error = S3Store::open(fake.port, &credentials(), &fake.pin, "nekoguruma", tuning)
            .await
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Untrusted { .. }),
            "{what}: {error}"
        );
        assert_nothing_sent(what, &fake);
    }
}

#[tokio::test]
async fn get_and_put_part_against_an_impostor_are_untrusted_and_send_nothing() {
    for (what, fake) in impostors().await {
        let store = store(&fake);
        let error = store
            .put_part(&upload(), 1, b"part bytes".to_vec())
            .await
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Untrusted { .. }),
            "{what}: {error}"
        );
        let error = store
            .get(&ObjectKey::generate().unwrap())
            .await
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Untrusted { .. }),
            "{what}: {error}"
        );
        assert_nothing_sent(what, &fake);
        assert!(
            !fake.raw_text().contains("part bytes"),
            "{what}: the part reached the peer"
        );
    }
}

#[tokio::test]
async fn the_urls_carry_the_pin_of_the_certificate_the_store_trusts() {
    let fake = Fake::start(|_, _| reply(200, "")).await;
    let store = store(&fake);
    let part = store.presign_part(&upload(), 1).unwrap();
    let get = store.presign_get(&ObjectKey::generate().unwrap()).unwrap();
    assert_eq!(part.pin(), &fake.pin);
    assert_eq!(get.pin(), &fake.pin);
    assert!(part.expose().starts_with("https://"));
    assert!(get.expose().starts_with("https://"));
}

// ---------------------------------------------------------------------------------------------
// TLS: a close without close_notify

#[tokio::test]
async fn a_body_complete_by_its_length_succeeds_when_the_peer_then_closes_without_close_notify() {
    // The scripted `Stream` step drops the connection after the bytes, which sends no
    // close_notify.
    let fake = Fake::start(|_, _| Step::Stream {
        status: 200,
        length: 6,
        send: b"abcdef".to_vec(),
        hold: false,
    })
    .await;
    let body = store(&fake)
        .get(&ObjectKey::generate().unwrap())
        .await
        .unwrap();
    assert_eq!(read_all(body).await.unwrap(), b"abcdef");
    // A control request: an empty answer, and one with a body.
    let empty = Fake::start(|_, _| Step::Stream {
        status: 200,
        length: 0,
        send: Vec::new(),
        hold: false,
    })
    .await;
    store(&empty)
        .put_part(&upload(), 1, b"x".to_vec())
        .await
        .unwrap();
    let listing = parts_xml(&[(1, 3)], None);
    let length = listing.len();
    let fake = Fake::start(move |_, _| Step::Stream {
        status: 200,
        length,
        send: listing.clone().into_bytes(),
        hold: false,
    })
    .await;
    let parts = store(&fake).list_parts(&upload()).await.unwrap();
    assert_eq!(parts, [Part { number: 1, size: 3 }]);
}

#[tokio::test]
async fn a_body_cut_short_or_ended_by_the_close_is_an_error_never_a_short_success() {
    // A control request whose body is cut short.
    let cut = Fake::start(|_, _| Step::Stream {
        status: 200,
        length: 10,
        send: b"abc".to_vec(),
        hold: false,
    })
    .await;
    let error = store(&cut)
        .put_part(&upload(), 1, b"x".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::Io { .. }), "{error}");
    // A control request whose answer has no length and ends with a close that is not a TLS
    // close: the bytes before it may be all of the body or not, so it is not a success.
    let delimited = Fake::start(|_, _| Step::CloseDelimited {
        status: 200,
        body: b"abc".to_vec(),
    })
    .await;
    let error = store(&delimited)
        .put_part(&upload(), 1, b"x".to_vec())
        .await
        .unwrap_err();
    assert!(matches!(error, StoreError::Io { .. }), "{error}");
    // The same on an object being read.
    let key = ObjectKey::generate().unwrap();
    let body = store(&delimited).get(&key).await;
    assert!(
        body.is_err() || read_all(body.unwrap()).await.is_err(),
        "a close-delimited object must not read as a success"
    );
}
