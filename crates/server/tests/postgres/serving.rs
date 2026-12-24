//! The guard and the health route over real TCP against a running server on an ephemeral port.
//! The requests are written by hand so that the test controls every header.
//!
//! Most tests serve over a pool that points at no database (health then answers 503); the ones
//! that need the database up start a throwaway PostgreSQL.

use std::time::Duration;

use std::sync::Arc;

use ngr_server_harness::http::{exchange, host_header};
use ngr_server_harness::postgres::TestPostgres;
use server::config::{Config, Database, Http, InstructionKeyConfig, Profile, UiConfig};
use server::{InstructionKey, Server, StartError, db};
use shared_crypto::SigningKey;
use sqlx::postgres::{PgConnectOptions, PgSslMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::support::ClosedPort;

/// A key made in memory, for the tests that do not start from the database.
fn test_key() -> Arc<InstructionKey> {
    Arc::new(InstructionKey::from_signer(Arc::new(
        SigningKey::generate().unwrap(),
    )))
}

fn request(method: &str, target: &str, headers: &[String]) -> String {
    let mut raw = format!("{method} {target} HTTP/1.1\r\n");
    for h in headers {
        raw.push_str(h);
        raw.push_str("\r\n");
    }
    raw.push_str("Connection: close\r\nContent-Length: 0\r\n\r\n");
    raw
}

/// A configuration over the database at `url`, on a port the system picks, with no object server
/// and no UI.
fn database_config(url: String, key: std::path::PathBuf, grace_secs: u64) -> Config {
    let mut database = Database::new(url);
    database.connect_timeout_secs = 5;
    Config {
        profile: Profile::Local,
        http: Http {
            port: 0,
            shutdown_grace_secs: grace_secs,
        },
        database,
        instruction_key: InstructionKeyConfig { path: key },
        object_server: None,
        ui: None,
    }
}

pub(crate) struct Running {
    pub(crate) addr: std::net::SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    pub(crate) force: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
    /// The port a pool points at when nothing listens on it, held while the server runs.
    pub(crate) _closed: Option<crate::support::ClosedPort>,
}

impl Running {
    /// Serves over a pool that points at a port nothing listens on.
    async fn start() -> Running {
        Running::start_with_grace(2).await
    }

    async fn start_with_grace(grace_secs: u64) -> Running {
        let closed = ClosedPort::new();
        let options = PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .port(closed.port())
            .ssl_mode(PgSslMode::Disable);
        let pool = db::pool_lazy(options, Duration::from_secs(1));
        let mut running = Running::serve(
            Http {
                port: 0,
                shutdown_grace_secs: grace_secs,
            },
            pool,
        )
        .await;
        running._closed = Some(closed);
        running
    }

    /// Starts as a deployment does: connect, migrate, bind.
    async fn start_with_database(pg: &TestPostgres, grace_secs: u64) -> Running {
        Running::start_configured(&database_config(pg.url(), pg.key_path(), grace_secs)).await
    }

    async fn start_configured(config: &Config) -> Running {
        let server = Server::start(config).await.unwrap();
        Running::spawn(server)
    }

    async fn serve(http: Http, pool: sqlx::PgPool) -> Running {
        Running::spawn(Server::bind(&http, pool, test_key()).await.unwrap())
    }

    pub(crate) fn spawn(server: Server) -> Running {
        let addr = server.local_addr();
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let (force, force_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            server
                .run(
                    async {
                        let _ = stop_rx.await;
                    },
                    async {
                        let _ = force_rx.await;
                    },
                )
                .await
                .unwrap();
        });
        Running {
            addr,
            stop: Some(stop),
            force: Some(force),
            task,
            _closed: None,
        }
    }

    pub(crate) fn host(&self) -> String {
        host_header(self.addr)
    }

    /// Sends the first stop signal and returns at once, without waiting for the listener to
    /// close: on Windows a connect to a closed port is retried for about two seconds before it
    /// is refused, so a test that times the stop itself must not include that probe.
    pub(crate) fn signal_stop(&mut self) {
        let _ = self.stop.take().unwrap().send(());
    }

    /// Begins the graceful stop and returns once the listener no longer accepts.
    pub(crate) async fn begin_stop(&mut self) {
        self.signal_stop();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(self.addr).await.is_ok() {
            assert!(std::time::Instant::now() < deadline, "still accepting");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn finish(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.joined().await;
    }

    pub(crate) async fn joined(self) {
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("run returns after the shutdown")
            .unwrap();
    }
}

#[tokio::test]
async fn a_configured_ui_directory_is_served() {
    let pg = TestPostgres::start();
    let ui = tempfile::tempdir().unwrap();
    std::fs::write(ui.path().join("index.html"), "<!doctype html>ui").unwrap();
    let mut config = database_config(pg.url(), pg.key_path(), 2);
    config.ui = Some(UiConfig {
        dir: ui.path().to_owned(),
    });
    let s = Running::start_configured(&config).await;
    // The files are read at the start: a later change on disk is not served.
    std::fs::write(ui.path().join("index.html"), "changed").unwrap();
    let r = exchange(s.addr, &request("GET", "/", &[s.host()])).await;
    assert_eq!(r.status, 200, "{}", r.head);
    assert_eq!(r.body, "<!doctype html>ui");
    assert!(r.header("content-security-policy").is_some(), "{}", r.head);
    let r = exchange(s.addr, &request("HEAD", "/", &[s.host()])).await;
    assert_eq!(r.status, 200, "{}", r.head);
    assert_eq!(r.body, "");
    let length = "<!doctype html>ui".len().to_string();
    assert_eq!(
        r.header("content-length"),
        Some(length.as_str()),
        "{}",
        r.head
    );
    s.finish().await;
}

#[tokio::test]
async fn a_refused_ui_directory_ends_the_start_before_the_database_is_asked() {
    let (_closed, url) =
        crate::support::refused_url(&ngr_server_harness::postgres::random_password());
    let dir = tempfile::tempdir().unwrap();
    let mut config = database_config(url, dir.path().join("instruction.key"), 2);
    config.ui = Some(UiConfig {
        dir: dir.path().join("no-such-ui"),
    });
    let error = Server::start(&config).await.unwrap_err();
    assert!(matches!(error, StartError::Ui(_)), "{error}");
    assert!(error.to_string().contains("no-such-ui"), "{error}");
}

#[tokio::test]
async fn the_listener_is_on_loopback_and_health_is_200() {
    let pg = TestPostgres::start();
    let s = Running::start_with_database(&pg, 2).await;
    assert_eq!(s.addr.ip().to_string(), "127.0.0.1");
    let r = exchange(s.addr, &request("GET", "/api/v1/health", &[s.host()])).await;
    assert_eq!(r.status, 200, "{}", r.head);
    assert_eq!(r.header("content-type"), Some("application/json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!(r.body.trim(), r#"{"status":"ok"}"#);
    s.finish().await;
}

#[tokio::test]
async fn health_is_503_when_the_database_is_down_and_200_when_it_is_up() {
    let mut pg = TestPostgres::start();
    let s = Running::start_with_database(&pg, 2).await;
    let ask = || request("GET", "/api/v1/health", &[s.host()]);
    assert_eq!(exchange(s.addr, &ask()).await.status, 200);

    pg.stop();
    let started = std::time::Instant::now();
    let r = exchange(s.addr, &ask()).await;
    assert_eq!(r.status, 503, "{}", r.head);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(r.header("content-type"), Some("application/problem+json"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert!(r.body.contains("\"status\":503"), "{}", r.body);
    assert!(
        !r.body.contains("127.0.0.1"),
        "the body names the database: {}",
        r.body
    );
    s.finish().await;
}

#[tokio::test]
async fn health_is_503_within_its_timeout_for_a_database_that_never_was_there() {
    let s = Running::start().await;
    let started = std::time::Instant::now();
    let r = exchange(s.addr, &request("GET", "/api/v1/health", &[s.host()])).await;
    assert_eq!(r.status, 503, "{}", r.head);
    assert!(started.elapsed() < server::health::DATABASE_TIMEOUT + Duration::from_secs(2));
    s.finish().await;
}

#[tokio::test]
async fn another_host_is_421_also_on_an_unknown_path() {
    let s = Running::start().await;
    for target in ["/api/v1/health", "/no/such/path"] {
        let r = exchange(
            s.addr,
            &request("GET", target, &["Host: attacker.example".to_owned()]),
        )
        .await;
        assert_eq!(r.status, 421, "{target}");
        assert_eq!(r.header("content-type"), Some("application/problem+json"));
        assert!(!r.body.contains("attacker"), "the body repeats the host");
    }
    let r = exchange(
        s.addr,
        &request("GET", "/api/v1/health", &["Host: [::1]:80".to_owned()]),
    )
    .await;
    assert_eq!(r.status, 421);
    s.finish().await;
}

#[tokio::test]
async fn an_unknown_path_with_the_right_host_is_404() {
    let s = Running::start().await;
    let r = exchange(s.addr, &request("GET", "/no/such/path", &[s.host()])).await;
    assert_eq!(r.status, 404);
    s.finish().await;
}

#[tokio::test]
async fn the_alias_is_redirected_with_307_for_every_method() {
    let s = Running::start().await;
    let port = s.addr.port();
    for method in ["GET", "POST", "DELETE"] {
        let r = exchange(
            s.addr,
            &request(
                method,
                "/api/v1/jobs?a=1",
                &[format!("Host: localhost:{port}")],
            ),
        )
        .await;
        assert_eq!(r.status, 307, "{method}");
        assert_eq!(
            r.header("location"),
            Some(format!("http://127.0.0.1:{port}/api/v1/jobs?a=1").as_str())
        );
        assert_eq!(r.header("cache-control"), Some("no-store"));
    }
    let r = exchange(
        s.addr,
        &request(
            "GET",
            "//other.example/x",
            &[format!("Host: localhost:{port}")],
        ),
    )
    .await;
    assert_eq!(
        r.header("location"),
        Some(format!("http://127.0.0.1:{port}//other.example/x").as_str())
    );
    s.finish().await;
}

#[tokio::test]
async fn a_foreign_origin_is_403_and_the_pinned_origin_passes() {
    let pg = TestPostgres::start();
    let s = Running::start_with_database(&pg, 2).await;
    let port = s.addr.port();
    for origin in [
        "null".to_owned(),
        "http://evil.example".to_owned(),
        format!("http://localhost:{port}"),
    ] {
        let r = exchange(
            s.addr,
            &request(
                "GET",
                "/api/v1/health",
                &[s.host(), format!("Origin: {origin}")],
            ),
        )
        .await;
        assert_eq!(r.status, 403, "{origin}");
    }
    let r = exchange(
        s.addr,
        &request(
            "GET",
            "/api/v1/health",
            &[s.host(), format!("Origin: http://127.0.0.1:{port}")],
        ),
    )
    .await;
    assert_eq!(r.status, 200);
    // A WebSocket handshake from another site is refused before any upgrade.
    let r = exchange(
        s.addr,
        &request(
            "GET",
            "/ws/v1",
            &[
                s.host(),
                "Upgrade: websocket".to_owned(),
                "Connection: Upgrade".to_owned(),
                "Origin: http://evil.example".to_owned(),
            ],
        ),
    )
    .await;
    assert_eq!(r.status, 403);
    s.finish().await;
}

#[tokio::test]
async fn a_request_without_a_host_header_is_400() {
    let s = Running::start().await;
    let r = exchange(s.addr, &request("GET", "/api/v1/health", &[])).await;
    assert_eq!(r.status, 400);
    let twice = [s.host(), s.host()];
    let r = exchange(s.addr, &request("GET", "/api/v1/health", &twice)).await;
    assert_eq!(r.status, 400);
    s.finish().await;
}

#[tokio::test]
async fn an_absolute_form_target_is_400() {
    let s = Running::start().await;
    let target = format!("http://127.0.0.1:{}/api/v1/health", s.addr.port());
    let r = exchange(s.addr, &request("GET", &target, &[s.host()])).await;
    assert_eq!(r.status, 400, "{}", r.head);
    s.finish().await;
}

#[tokio::test]
async fn a_cleartext_http2_preface_is_refused_as_http1() {
    // Only HTTP/1 is served, also when another crate in the build enables HTTP/2 in hyper: a
    // client that speaks HTTP/2 from the first byte gets an HTTP/1.1 error status or a closed
    // connection, never a SETTINGS frame (which would start with a zero byte).
    let s = Running::start().await;
    let mut stream = TcpStream::connect(s.addr).await.unwrap();
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buf))
        .await
        .expect("the connection ends");
    let text = String::from_utf8_lossy(&buf);
    assert!(
        buf.is_empty() || text.starts_with("HTTP/1.1 4") || text.starts_with("HTTP/1.1 5"),
        "{buf:?}"
    );
    assert_ne!(buf.first(), Some(&0), "an HTTP/2 frame: {buf:?}");
    s.finish().await;
}

#[tokio::test]
async fn a_rejected_request_never_sees_the_routers_answer() {
    // The guard runs before routing: a wrong method on a known path is 405 with `Allow` for a
    // right Host, but a wrong Host gets 421 and nothing of the method router.
    let s = Running::start().await;
    let r = exchange(
        s.addr,
        &request(
            "POST",
            "/api/v1/health",
            &["Host: attacker.example".to_owned()],
        ),
    )
    .await;
    assert_eq!(r.status, 421);
    assert_eq!(r.header("allow"), None, "{}", r.head);
    let r = exchange(s.addr, &request("POST", "/api/v1/health", &[s.host()])).await;
    assert_eq!(r.status, 405);
    assert!(r.header("allow").is_some(), "{}", r.head);
    s.finish().await;
}

#[tokio::test]
async fn a_slow_request_head_is_dropped_after_the_header_read_timeout() {
    let s = Running::start_with_grace(30).await;
    let mut idle = TcpStream::connect(s.addr).await.unwrap();
    idle.write_all(b"GET /api/v1/health HTTP/1.1\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let started = std::time::Instant::now();
    let _ = tokio::time::timeout(Duration::from_secs(20), idle.read_to_end(&mut buf))
        .await
        .expect("the server drops the connection");
    let waited = started.elapsed();
    assert!(
        waited >= server::HEADER_READ_TIMEOUT.mul_f32(0.5)
            && waited < server::HEADER_READ_TIMEOUT * 3,
        "{waited:?}"
    );
    s.finish().await;
}

#[tokio::test]
async fn a_request_in_flight_finishes_during_the_grace_period() {
    let pg = TestPostgres::start();
    let mut s = Running::start_with_database(&pg, 30).await;
    let mut partial = TcpStream::connect(s.addr).await.unwrap();
    partial
        .write_all(format!("GET /api/v1/health HTTP/1.1\r\n{}\r\n", s.host()).as_bytes())
        .await
        .unwrap();
    // The server accepts in order, so once a later connection has been answered, `partial` has
    // been accepted too and the stop cannot reset it from the backlog.
    let r = exchange(s.addr, &request("GET", "/api/v1/health", &[s.host()])).await;
    assert_eq!(r.status, 200);
    // The stop has begun once the listener refuses; the request head is still incomplete.
    s.begin_stop().await;
    partial
        .write_all(b"Connection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), partial.read_to_end(&mut buf))
        .await
        .expect("the answer arrives");
    let text = String::from_utf8_lossy(&buf);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    s.joined().await;
}

#[tokio::test]
async fn a_request_that_never_completes_does_not_outlast_the_grace_period() {
    let s = Running::start().await;
    let mut idle = TcpStream::connect(s.addr).await.unwrap();
    idle.write_all(b"GET /api/v1/health HTTP/1.1\r\n")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    s.finish().await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_second_stop_signal_ends_the_wait_at_once() {
    let mut s = Running::start_with_grace(30).await;
    let mut idle = TcpStream::connect(s.addr).await.unwrap();
    idle.write_all(b"GET /api/v1/health HTTP/1.1\r\n")
        .await
        .unwrap();
    s.begin_stop().await;
    let started = std::time::Instant::now();
    let _ = s.force.take().unwrap().send(());
    s.joined().await;
    assert!(
        started.elapsed() < server::HEADER_READ_TIMEOUT,
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn start_fails_when_the_port_is_taken() {
    let s = Running::start().await;
    let closed = ClosedPort::new();
    let options = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(closed.port())
        .ssl_mode(PgSslMode::Disable);
    let http = Http {
        port: s.addr.port(),
        shutdown_grace_secs: 2,
    };
    let pool = db::pool_lazy(options, Duration::from_secs(1));
    Server::bind(&http, pool, test_key()).await.unwrap_err();
    s.finish().await;
}

/// Connects, sends a registration request that declares a body over the limit with only its first
/// bytes, and reads the early 413 until the server ends its side. The connection stays open.
async fn answered_early(s: &Running) -> TcpStream {
    let mut stream = TcpStream::connect(s.addr).await.unwrap();
    let head = format!(
        "POST /api/v1/agents/register HTTP/1.1\r\n{}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: 65536\r\n\r\n",
        s.host()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&[b'x'; 100]).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buf))
        .await
        .expect("the server ends its side after the answer")
        .expect("the answer is read");
    let text = String::from_utf8_lossy(&buf);
    assert!(text.starts_with("HTTP/1.1 413"), "{text}");
    stream
}

/// Writes `bytes` twice, 100 ms apart, so that a reset the first write provokes fails the second.
async fn write_twice(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    stream.write_all(bytes).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    stream.write_all(bytes).await
}

/// After an early answer the server reads what the client still sends for a bounded time
/// (ADR-537): writes succeed well inside the bound and fail once the server has dropped the
/// socket after it.
#[tokio::test]
async fn after_an_early_answer_the_server_reads_until_its_linger_bound() {
    let s = Running::start_with_grace(2).await;
    let mut stream = answered_early(&s).await;
    let answered = std::time::Instant::now();
    write_twice(&mut stream, &[b'x'; 1000])
        .await
        .expect("the server reads right after its answer");
    tokio::time::sleep_until((answered + Duration::from_secs(3)).into()).await;
    write_twice(&mut stream, &[b'x'; 1000])
        .await
        .expect("the server still reads inside its bound");
    tokio::time::sleep_until((answered + Duration::from_secs(7)).into()).await;
    let mut dropped = false;
    for _ in 0..10 {
        if write_twice(&mut stream, &[b'x'; 1000]).await.is_err() {
            dropped = true;
            break;
        }
    }
    assert!(dropped, "the server dropped the socket after its bound");
    s.finish().await;
}

/// A stop ends the reading after an early answer at once: it does not wait for the bound.
#[tokio::test]
async fn a_stop_ends_the_reading_after_an_early_answer_at_once() {
    let s = Running::start_with_grace(30).await;
    let stream = answered_early(&s).await;
    let started = std::time::Instant::now();
    s.finish().await;
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
    drop(stream);
}
