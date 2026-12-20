//! Helpers of the server's database tests that need the `server` crate itself. The throwaway
//! PostgreSQL, the server binary as a child, the ports and the Web API client are in
//! `ngr-server-harness` (ADR-514), which the hardware checks share.

use ngr_server_harness::ports::{LOST_PORT_EXIT, PORT_ATTEMPTS, free_port};
use ngr_server_harness::server::ServerBinary;
use server::config::ObjectServerConfig;
use server::object_server::{ObjectServer, ObjectServerError, Tuning};

/// The binaries Cargo built for these tests: `ngr-server`, with the fake object server
/// (`src/bin/ngr-fake-object-server.rs`) as its object server.
pub fn binaries() -> ServerBinary {
    ServerBinary::new(
        env!("CARGO_BIN_EXE_ngr-server"),
        env!("CARGO_BIN_EXE_ngr-fake-object-server"),
    )
}

/// The harness's client writes the origin the server pins, so its requests pass the local
/// profile's guard (design 14.4).
#[test]
fn the_harness_writes_the_origin_the_server_pins() {
    for port in [80, 443, 8080, 65535] {
        assert_eq!(
            ngr_server_harness::http::pinned_origin(port),
            server::local_guard::pinned_origin(port),
            "port {port}"
        );
    }
}

/// A loopback port that nothing listens on. The socket is bound and never listens, and it holds
/// the port for as long as the value lives, so no other test process can take it and every
/// connection to it is refused. A port bound and then released could be taken meanwhile. Keep
/// the value for as long as the test uses the port.
pub struct ClosedPort(tokio::net::TcpSocket);

impl ClosedPort {
    pub fn new() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().expect("a socket");
        socket
            .bind((std::net::Ipv4Addr::LOCALHOST, 0).into())
            .expect("a loopback port");
        Self(socket)
    }

    pub fn port(&self) -> u16 {
        self.0.local_addr().expect("a bound socket").port()
    }
}

/// The URL of a PostgreSQL that is not there: a port that nothing listens on, held by the
/// returned guard, which the caller keeps while the URL is in use.
pub fn refused_url(password: &str) -> (ClosedPort, String) {
    let closed = ClosedPort::new();
    let url = format!(
        "postgres://ngr:{password}@127.0.0.1:{}/nekoguruma",
        closed.port()
    );
    (closed, url)
}

/// Runs `start` with a port that was free a moment ago, and again with a fresh port when it fails
/// with an error that `lost` (given the error and the port) calls the loss of the port to another
/// process, at most `PORT_ATTEMPTS` times in all. Returns the last result and the port it used.
/// For a child process that binds the port itself: a port picked and released is only free for a
/// moment. Each retry is printed, so that it shows in the test's output.
pub async fn retry_on_lost_port<T, E, Fut>(
    mut start: impl FnMut(u16) -> Fut,
    lost: impl Fn(&E, u16) -> bool,
) -> (Result<T, E>, u16)
where
    E: std::fmt::Display,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut attempt = 1;
    loop {
        let port = free_port();
        let result = start(port).await;
        match &result {
            Err(error) if attempt < PORT_ATTEMPTS && lost(error, port) => {
                eprintln!("port {port} was lost (attempt {attempt}): {error}; trying a new port");
                attempt += 1;
            }
            _ => return (result, port),
        }
    }
}

/// The object server's own check found the port taken.
pub fn object_port_taken(error: &ObjectServerError) -> bool {
    matches!(error, ObjectServerError::PortTaken { .. })
}

/// Whether a rendered exit status is the fake's lost-port status (`exit status: 98` on Unix,
/// `exit code: 98` on Windows).
fn is_lost_port_status(how: &str) -> bool {
    how.ends_with(&format!(": {LOST_PORT_EXIT}"))
}

/// Whether something accepts a connection on the loopback port now.
fn answers(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)),
        std::time::Duration::from_millis(300),
    )
    .is_ok()
}

/// The port was lost to another process: taken before the spawn (`PortTaken`), or the child ended
/// because its bind failed. The fake says so with `LOST_PORT_EXIT`. The real object server ends
/// with status 1 and an "Address in use" line that the start's error does not carry, so for any
/// other end of the child the port counts as lost when something answers on it now (the child
/// itself never got ready, so it is not the one that does).
pub fn object_port_lost(error: &ObjectServerError, port: u16) -> bool {
    object_port_taken(error)
        || matches!(error, ObjectServerError::ExitedBeforeReady(how)
            if is_lost_port_status(how) || answers(port))
}

/// `ObjectServer::start` on `config` with a fresh port for each attempt (`retry_on_lost_port`).
/// Returns the result and the last port tried.
pub async fn start_object_server(
    config: &ObjectServerConfig,
    tuning: &Tuning,
) -> (Result<ObjectServer, ObjectServerError>, u16) {
    retry_on_lost_port(
        |port| {
            let mut config = config.clone();
            config.port = Some(port);
            async move { ObjectServer::start(&config, 1, tuning).await }
        },
        object_port_lost,
    )
    .await
}

#[test]
fn a_lost_port_is_told_from_an_end_on_purpose() {
    let ended = |how: &str| ObjectServerError::ExitedBeforeReady(how.to_owned());
    // Held for the whole test: a released port could be taken and answer, which would make
    // the negative cases below count as lost ports.
    let closed = ClosedPort::new();
    let silent = closed.port();
    assert!(object_port_lost(
        &ObjectServerError::PortTaken { port: 1 },
        silent
    ));
    assert!(object_port_lost(
        &ended("exited with exit status: 98"),
        silent
    ));
    assert!(object_port_lost(
        &ended("exited with exit code: 98"),
        silent
    ));
    assert!(!object_port_lost(
        &ended("exited with exit status: 7"),
        silent
    ));
    assert!(!object_port_lost(
        &ended("exited with exit status: 198"),
        silent
    ));
    // Something answers on the port: the child's end was a lost port whatever its status.
    let holder = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    assert!(object_port_lost(&ended("exited with exit status: 1"), port));
}

/// The status of `GET <path>` over TLS to `addr`, within ten seconds, accepting only the
/// certificate `pin` names (the object server's, ADR-505). An error is the connection's, the
/// handshake's refusal included.
pub async fn pinned_get(
    addr: std::net::SocketAddr,
    pin: &ngr_pinned_tls::CertPin,
    path: &str,
) -> std::io::Result<u16> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let attempt = async {
        let tcp = tokio::net::TcpStream::connect(addr).await?;
        let mut stream = ngr_pinned_tls::connect(pin, tcp)
            .await
            .map_err(std::io::Error::other)?;
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        // The status line is all that is read; the peer may close without a close_notify.
        let mut text = String::new();
        let mut buf = [0u8; 512];
        while !text.contains("\r\n") {
            match stream.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => text.push_str(&String::from_utf8_lossy(&buf[..n])),
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(error),
            }
        }
        text.split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| std::io::Error::other(format!("no status line in {text:?}")))
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), attempt)
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

/// One HTTP/1 request over TLS to the object server at `url` (a presigned URL), accepting only the
/// certificate `pin` names (ADR-505): the status, the answer's `etag` and its body. A body with
/// a `content-length` is always sent, empty included.
pub(crate) async fn tls_request(
    method: &str,
    url: &str,
    pin: &ngr_pinned_tls::CertPin,
    body: Vec<u8>,
) -> (u16, Option<String>, Vec<u8>) {
    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;
    use hyper::client::conn::http1;
    use hyper_util::rt::TokioIo;
    let url: url::Url = url.parse().unwrap();
    assert_eq!(url.scheme(), "https", "an object URL is https");
    let addr = (
        url.host_str().unwrap(),
        url.port_or_known_default().unwrap(),
    );
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let stream = ngr_pinned_tls::connect(pin, tcp)
        .await
        .expect("the object server presents the pinned certificate");
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(connection);
    let target = format!("{}?{}", url.path(), url.query().unwrap_or_default());
    let request = hyper::Request::builder()
        .method(method)
        .uri(target)
        .header("host", format!("{}:{}", addr.0, addr.1))
        .header("content-length", body.len())
        .header("connection", "close")
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    let status = response.status().as_u16();
    let etag = response
        .headers()
        .get("etag")
        .map(|v| v.to_str().unwrap().to_owned());
    let body = response
        .into_body()
        .collect()
        .await
        .expect("the answer's body is complete")
        .to_bytes();
    (status, etag, body.to_vec())
}

/// The log of the whole test process, for a test whose server logs on other threads: the one
/// process-wide subscriber, set on the first call. It keeps every event at `info` and above in the
/// returned buffer, which every test that calls this shares (so a test looks only for its own
/// values in it), and writes the object server's forwarded lines (target `object_server`, ADR-551)
/// and every other event at `warn` and above (the server's own word on a step that failed, such as
/// which object-store request answered what, and sqlx's warning for a statement that took a second
/// or more, which shows a slow database) through the test runner's output capture, which shows them
/// for a failing test only: libtest captures the test's thread and the threads it starts (a
/// runtime's workers), nextest the whole process. A test that set a process-wide subscriber of its
/// own would take the place of the other's, under `cargo test`, which runs the tests in one
/// process; every one goes through here instead. On a thread where a test has set its own
/// subscriber (`capture()`), events go to that one alone, so such a test finds the forwarded lines
/// in its own capture.
pub(crate) fn process_log() -> crate::redeem::Captured {
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::SubscriberExt;
    static LOG: std::sync::OnceLock<crate::redeem::Captured> = std::sync::OnceLock::new();
    LOG.get_or_init(|| {
        pin_dispatchers();
        let captured = crate::redeem::Captured::default();
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(captured.clone())
                    .with_ansi(false)
                    .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .with_test_writer()
                    .with_ansi(false)
                    .with_filter(
                        tracing_subscriber::filter::Targets::new()
                            .with_target("object_server", tracing::Level::INFO)
                            .with_default(tracing::Level::WARN),
                    ),
            );
        tracing::subscriber::set_global_default(subscriber)
            .expect("only process_log sets the process-wide subscriber");
        captured
    })
    .clone()
}

/// Keeps one dispatcher registered for the life of the test process, so that a tracing callsite's
/// interest is never decided by the thread that happens to reach it first. With exactly one
/// dispatcher in existence, tracing takes a new callsite's interest from the default dispatcher
/// of the reaching thread; a thread with no subscriber then caches "never" for the callsite, and a
/// test that captures the log on another thread sees nothing. A second, silent dispatcher makes
/// tracing combine the interests of all of them. Call it before installing a capturing subscriber.
pub(crate) fn pin_dispatchers() {
    static PIN: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    PIN.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}

// ---------------------------------------------------------------------------------------------
// The server's answer proof (ADR-504)

/// What the agent knows of a request it made, from which it builds the transcript of the answer
/// it expects and checks `Ngr-Server-Proof` the way the agent does (design 14.4).
pub struct Answered<'a> {
    /// The server's instruction key, as the agent holds it from registration.
    pub public: &'a shared_crypto::PublicKey,
    /// The audience the agent pinned.
    pub audience: &'a shared_crypto::proof::Audience,
    pub agent_id: &'a str,
    pub nonce: [u8; 32],
    pub method: &'a str,
    /// The request target as the agent sent it.
    pub target: &'a str,
    /// The request body as sent; empty for a GET and an upgrade.
    pub request_body: &'a [u8],
}

impl Answered<'_> {
    /// Asserts that the answer carries exactly one `Ngr-Server-Proof` that verifies for `status`
    /// and `answer_body`, and that the answer has no content coding (the digests are over the
    /// bytes as sent).
    pub fn verify_parts(&self, status: u16, headers: &[(&str, &str)], answer_body: &[u8]) {
        use base64::Engine;
        use shared_crypto::answer::{AnswerTranscript, body_digest, verify};
        let has = |name: &str| {
            headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| *v)
                .collect::<Vec<_>>()
        };
        assert!(has("content-encoding").is_empty(), "a content coding");
        let proofs = has(shared_proto::PROOF_HEADER);
        assert_eq!(proofs.len(), 1, "one Ngr-Server-Proof header");
        let signature = base64::engine::general_purpose::STANDARD
            .decode(proofs[0])
            .expect("the proof is base64");
        let signature = shared_crypto::Signature::from_bytes(&signature).expect("64 bytes");
        let transcript = AnswerTranscript::new(
            self.audience,
            self.agent_id,
            self.nonce,
            self.method,
            self.target,
            body_digest(self.request_body),
            status,
            body_digest(answer_body),
        )
        .unwrap();
        verify(self.public, &transcript, &signature).expect("the proof verifies");
    }

    /// [`Answered::verify_parts`] for a reply read off a socket.
    pub fn verify(&self, status: u16, reply: &ngr_server_harness::http::Reply) {
        assert_eq!(reply.status, status, "{}", reply.head);
        let headers: Vec<(&str, &str)> = reply
            .head
            .lines()
            .skip(1)
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k, v.trim()))
            .collect();
        self.verify_parts(status, &headers, reply.body.as_bytes());
    }
}

/// Asserts that a reply carries no answer proof.
pub fn assert_unproved(reply: &ngr_server_harness::http::Reply, what: &str) {
    assert!(
        reply.header(shared_proto::PROOF_HEADER).is_none(),
        "{what}: an unproved answer carries a proof: {}",
        reply.head
    );
}

/// A raw HTTP/1 POST to `path` with the `Host` line `host`, `Connection: close`, the header lines
/// `headers` and an optional content type.
pub fn post_with<H: AsRef<str>>(
    host: &str,
    path: &str,
    content_type: Option<&str>,
    headers: &[H],
    body: &str,
) -> String {
    let mut raw = format!("POST {path} HTTP/1.1\r\n{host}\r\nConnection: close\r\n");
    for header in headers {
        raw.push_str(&format!("{}\r\n", header.as_ref()));
    }
    if let Some(content_type) = content_type {
        raw.push_str(&format!("Content-Type: {content_type}\r\n"));
    }
    raw.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    raw
}
