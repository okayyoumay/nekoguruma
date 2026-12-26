//! The loopback listener of on-site approval (ADR-579), over real HTTP on the loopback address.
//! Time is not paused: the sockets run in real time, and the device clock is the test's.

use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::Mutex as StdMutex;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing_subscriber::fmt::MakeWriter;

use super::on_site::{Token, actuator_test, approved, ran, rig_on_a_manual_clock};
use super::*;
use crate::intake::listener::{Limits, MAX_BODY};

const ORIGIN: &str = "http://127.0.0.1:8080";

/// A port that nothing held a moment ago.
fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A rig whose intake listens on `port`.
fn listening(port: u16) -> (Rig, Arc<super::on_site::ManualClock>) {
    let (rig, clock) = rig_on_a_manual_clock("personal");
    rig.intake.listen_for_decisions(port, ORIGIN.to_owned());
    (rig, clock)
}

async fn connect(port: u16) -> io::Result<TcpStream> {
    TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await
}

/// Whether the listener of `rig` answers on `port`. A connection alone does not say so: the port
/// was free only a moment before the test took it, and another program may hold it. The probe
/// decides a job that does not exist with a token signed for `rig`, which only that rig's
/// listener answers as not waiting, or as expired once the test's clock has passed the token.
async fn is_open(rig: &Rig, port: u16) -> bool {
    let token = Token::of(999).seal(&rig.signer);
    let probe = Request::decision(port, 999, &token);
    let reply = tokio::time::timeout(Duration::from_secs(5), probe.try_send(port)).await;
    let Ok(Ok(reply)) = reply else {
        return false;
    };
    reply.header("access-control-allow-origin") == Some(ORIGIN)
        && matches!(
            reply.code().as_deref(),
            Some("NOT_WAITING" | "TOKEN_EXPIRED")
        )
}

/// Waits until the listener of `rig` answers on `port`, or no longer does when `open` is false.
async fn until_open(rig: &Rig, port: u16, open: bool) {
    for _ in 0..600 {
        if is_open(rig, port).await == open {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the listener on port {port} did not come to be open: {open}");
}

/// What a request got: the status, the head in lower case and the body.
#[derive(Debug)]
struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn code(&self) -> Option<String> {
        let value: serde_json::Value = serde_json::from_str(&self.body).ok()?;
        value["code"].as_str().map(str::to_owned)
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (found, value) = line.split_once(':')?;
            (found == name).then(|| value.trim())
        })
    }
}

struct Request {
    method: &'static str,
    path: String,
    host: String,
    origin: Option<&'static str>,
    marker: Option<&'static str>,
    body: String,
}

impl Request {
    /// The request a page of the server's origin makes to decide `job`.
    fn decision(port: u16, job: u32, token: &[u8]) -> Request {
        Request {
            method: "POST",
            path: format!("/v1/jobs/{}/on-site-decision", job_id(job)),
            host: format!("127.0.0.1:{port}"),
            origin: Some(ORIGIN),
            marker: Some("1"),
            body: serde_json::json!({ "token": STANDARD.encode(token) }).to_string(),
        }
    }

    async fn send(&self, port: u16) -> Reply {
        tokio::time::timeout(Duration::from_secs(30), self.try_send(port))
            .await
            .expect("an answer in time")
            .unwrap()
    }

    /// The answer, or an error when nothing that speaks HTTP answers on `port`.
    async fn try_send(&self, port: u16) -> io::Result<Reply> {
        let mut text = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n",
            self.method, self.path, self.host
        );
        if let Some(origin) = self.origin {
            text.push_str(&format!("Origin: {origin}\r\n"));
        }
        if let Some(marker) = self.marker {
            text.push_str(&format!("Ngr-Request: {marker}\r\n"));
        }
        text.push_str(&format!(
            "Content-Length: {}\r\n\r\n{}",
            self.body.len(),
            self.body
        ));
        let mut stream = connect(port).await?;
        stream.write_all(text.as_bytes()).await?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).await?;
        let not_http = || io::Error::other("not an HTTP answer");
        let answer = String::from_utf8(answer).map_err(io::Error::other)?;
        let (head, body) = answer.split_once("\r\n\r\n").ok_or_else(not_http)?;
        let status = head.split(' ').nth(1).and_then(|code| code.parse().ok());
        Ok(Reply {
            status: status.ok_or_else(not_http)?,
            head: head.to_ascii_lowercase(),
            body: body.to_owned(),
        })
    }
}

fn assert_answer(reply: &Reply, status: u16, code: Option<&str>) {
    assert_eq!(
        (reply.status, reply.code().as_deref()),
        (status, code),
        "{reply:?}"
    );
}

/// A captured operational log.
#[derive(Clone, Default)]
struct Log(Arc<StdMutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Log {
    type Writer = Log;

    fn make_writer(&'a self) -> Log {
        self.clone()
    }
}

/// Captures the events of this thread at every level, for as long as the guard lives.
fn capture() -> (Log, tracing::Dispatch, tracing::subscriber::DefaultGuard) {
    let log = Log::default();
    // While only one subscriber lives, a call site first reached on another test's thread, which
    // has none, is cached as disabled; with a second one alive every subscriber is asked.
    let second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish(),
    );
    tracing::callsite::rebuild_interest_cache();
    (log, second, guard)
}

#[tokio::test]
async fn the_port_is_open_only_while_a_job_waits_and_an_approval_lets_the_job_go_on() {
    let (log, _second, _guard) = capture();
    let port = free_port();
    let (rig, _clock) = listening(port);
    assert!(!is_open(&rig, port).await, "no job waits");

    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    until_open(&rig, port, true).await;

    let token = Token::of(1).seal(&rig.signer);
    let reply = Request::decision(port, 1, &token).send(port).await;
    assert_answer(&reply, 204, None);
    assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN));
    assert_eq!(rig.ended(1).await, ran());
    assert_eq!(rig.events(1).await, [approved(true), ran()]);
    until_open(&rig, port, false).await;

    let text = log.text();
    assert!(text.contains(&job_id(1)), "the request is logged: {text}");
    assert!(!text.contains(&STANDARD.encode(&token)), "{text}");
}

impl Log {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test]
async fn a_refusal_ends_the_job_cancelled() {
    let port = free_port();
    let (rig, _clock) = listening(port);
    rig.deliver_recorded(&actuator_test(1)).await;
    until_open(&rig, port, true).await;
    let token = Token::refusal(1).seal(&rig.signer);
    let reply = Request::decision(port, 1, &token).send(port).await;
    assert_answer(&reply, 204, None);
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert_eq!(
        rig.events(1).await,
        [approved(false), state("cancelled", None)]
    );
    assert_eq!(rig.vci_lookups(), 0);
}

#[tokio::test]
async fn a_request_that_is_not_a_valid_decision_of_a_waiting_job_takes_nothing() {
    let port = free_port();
    let (rig, _clock) = listening(port);
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    until_open(&rig, port, true).await;
    let good = Token::of(1).seal(&rig.signer);
    let request = || Request::decision(port, 1, &good);
    let with_token = |job: u32, token: &[u8]| Request::decision(port, job, token);

    // The token and the job.
    let expired = Token {
        expires_at: NOW,
        issued_at: NOW - 300,
        ..Token::of(1)
    };
    let reply = with_token(1, &expired.seal(&rig.signer)).send(port).await;
    assert_answer(&reply, 403, Some("TOKEN_EXPIRED"));
    assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN));
    let other_key = SigningKey::generate().unwrap();
    for token in [
        Token::of(1).seal(&other_key),
        Token::of(2).seal(&rig.signer),
        Token {
            operator: "someone-else",
            ..Token::of(1)
        }
        .seal(&rig.signer),
        b"not a token".to_vec(),
    ] {
        let reply = with_token(1, &token).send(port).await;
        assert_answer(&reply, 403, Some("TOKEN_REFUSED"));
    }
    // A token of another agent: the page is to ask again, since it may have reached the listener
    // of another account's agent.
    let other_agent = Token {
        agent: "0194f0a2-7c3e-7d11-8a52-000000000999",
        ..Token::of(1)
    };
    let reply = with_token(1, &other_agent.seal(&rig.signer))
        .send(port)
        .await;
    assert_answer(&reply, 409, Some("NOT_WAITING"));
    let mut not_base64 = request();
    not_base64.body = r#"{"token":"***"}"#.to_owned();
    assert_answer(&not_base64.send(port).await, 403, Some("TOKEN_REFUSED"));
    let reply = with_token(2, &Token::of(2).seal(&rig.signer))
        .send(port)
        .await;
    assert_answer(&reply, 409, Some("NOT_WAITING"));

    // The guard and the custom header.
    for marker in [None, Some("0"), Some("true")] {
        let mut without = request();
        without.marker = marker;
        assert_answer(&without.send(port).await, 403, None);
    }
    for origin in [None, Some("http://evil.example"), Some("null")] {
        let mut foreign = request();
        foreign.origin = origin;
        let reply = foreign.send(port).await;
        assert_answer(&reply, 403, None);
        assert_eq!(reply.header("access-control-allow-origin"), None);
    }
    let mut rebound = request();
    rebound.host = format!("evil.example:{port}");
    assert_answer(&rebound.send(port).await, 421, None);
    let mut alias = request();
    alias.host = format!("localhost:{port}");
    let reply = alias.send(port).await;
    assert_eq!(reply.status, 307, "{reply:?}");

    // The route, the method and the body.
    let mut path = request();
    path.path = format!("/v1/jobs/{}", job_id(1));
    assert_answer(&path.send(port).await, 404, None);
    let canonical = job_id(1);
    let not_canonical = [
        canonical.to_uppercase(),
        canonical.replace('-', "%2D"),
        "not-a-job".to_owned(),
    ];
    for job in not_canonical {
        assert_ne!(job, canonical);
        let mut path = request();
        path.path = format!("/v1/jobs/{job}/on-site-decision");
        assert_answer(&path.send(port).await, 404, None);
    }
    let mut method = request();
    method.method = "PUT";
    assert_answer(&method.send(port).await, 405, None);
    for body in [
        "",
        "{}",
        r#"{"token":1}"#,
        r#"{"token":"AA==","decision":"approve"}"#,
        r#"{"token":"AA==","more":1}"#,
    ] {
        let mut malformed = request();
        malformed.body = body.to_owned();
        assert_answer(&malformed.send(port).await, 400, None);
    }
    let mut largest = request();
    largest.body = " ".repeat(MAX_BODY);
    assert_answer(&largest.send(port).await, 400, None);
    largest.body.push(' ');
    assert_answer(&largest.send(port).await, 413, None);

    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), Some(1));
    assert!(rig.events(1).await.is_empty());
}

#[tokio::test]
async fn a_preflight_of_the_server_origin_allows_the_post_without_credentials() {
    let port = free_port();
    let (rig, _clock) = listening(port);
    rig.deliver_recorded(&actuator_test(1)).await;
    until_open(&rig, port, true).await;
    let mut preflight = Request::decision(port, 1, b"");
    preflight.method = "OPTIONS";
    preflight.marker = None;
    preflight.body = String::new();
    let reply = preflight.send(port).await;
    assert_eq!(reply.status, 204, "{reply:?}");
    assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN));
    assert_eq!(reply.header("access-control-allow-methods"), Some("post"));
    assert_eq!(
        reply.header("access-control-allow-headers"),
        Some("content-type, ngr-request")
    );
    assert_eq!(reply.header("access-control-allow-credentials"), None);

    preflight.origin = Some("http://127.0.0.1:8081");
    let reply = preflight.send(port).await;
    assert_answer(&reply, 403, None);
    assert_eq!(reply.header("access-control-allow-origin"), None);
    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), Some(1));
}

#[tokio::test]
async fn a_port_another_program_holds_is_bound_once_it_is_free() {
    let holder = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    let (rig, _clock) = listening(port);
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    // Longer than the listener takes to find the port held.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), Some(1));
    drop(holder);

    let token = Token::of(1).seal(&rig.signer);
    until_open(&rig, port, true).await;
    let reply = Request::decision(port, 1, &token).send(port).await;
    assert_answer(&reply, 204, None);
}

#[tokio::test]
async fn the_port_closes_at_the_start_deadline_of_the_waiting_job() {
    let port = free_port();
    let (rig, clock) = listening(port);
    let spec = actuator_test(1);
    let deadline = NOW + spec.deadline_in;
    rig.deliver_recorded(&spec).await;
    until_open(&rig, port, true).await;
    clock.set(deadline);
    until_open(&rig, port, false).await;
}

#[tokio::test]
async fn the_port_closes_when_the_waiting_job_is_cancelled_or_the_agent_stops() {
    let port = free_port();
    let (rig, _clock) = listening(port);
    rig.deliver_recorded(&actuator_test(1)).await;
    until_open(&rig, port, true).await;
    rig.intake.cancel(&job_id(1));
    until_open(&rig, port, false).await;

    rig.deliver_recorded(&actuator_test(2)).await;
    until_open(&rig, port, true).await;
    rig.handle.stop();
    until_open(&rig, port, false).await;
}

/// A rig whose intake listens on `port` within `limits`, with a job waiting.
async fn listening_within(port: u16, limits: Limits) -> Rig {
    let (rig, _clock) = rig_on_a_manual_clock("personal");
    rig.intake.listen_within(port, ORIGIN.to_owned(), limits);
    rig.deliver_recorded(&actuator_test(1)).await;
    until_open(&rig, port, true).await;
    rig
}

/// What the listener sends before it closes a connection that was sent `text`, which has to
/// happen well before the listener's usual 10 seconds.
async fn until_closed(mut stream: TcpStream, text: &str) -> String {
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    // A close with unread input can be a reset.
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut answer))
        .await
        .expect("the listener closes the connection");
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test]
async fn a_request_that_does_not_arrive_in_time_is_given_up() {
    let port = free_port();
    let limits = Limits {
        read_timeout: Duration::from_millis(500),
        ..Limits::default()
    };
    let rig = listening_within(port, limits).await;

    // A head that stops part way.
    let stream = connect(port).await.unwrap();
    until_closed(stream, "POST /v1/jobs/").await;
    // A body that stops part way.
    let stream = connect(port).await.unwrap();
    let head = format!(
        "POST /v1/jobs/{}/on-site-decision HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         Content-Length: 100\r\n\r\n{{",
        job_id(1)
    );
    let answer = until_closed(stream, &head).await;
    assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");

    assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), Some(1));
}

#[tokio::test]
async fn a_connection_over_the_cap_is_closed_unanswered() {
    let port = free_port();
    let limits = Limits {
        max_connections: 1,
        ..Limits::default()
    };
    let rig = listening_within(port, limits).await;
    // The probe's connection can still hold the one place for a moment.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let held = connect(port).await.unwrap();
    let over = connect(port).await.unwrap();
    assert_eq!(until_closed(over, "").await, "");
    drop(held);
    until_open(&rig, port, true).await;
}

#[tokio::test]
async fn a_port_that_cannot_be_bound_is_warned_about_once_for_each_wait() {
    const WARNING: &str = "cannot listen for on-site approval";
    let (log, _second, _guard) = capture();
    let holder = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    let (rig, _clock) = rig_on_a_manual_clock("personal");
    let limits = Limits {
        bind_retry: Duration::from_millis(20),
        ..Limits::default()
    };
    rig.intake.listen_within(port, ORIGIN.to_owned(), limits);
    let warnings = || log.text().matches(WARNING).count();

    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    // Many retries.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(warnings(), 1, "{}", log.text());

    // No job waits, and then another does: it is warned about again, once.
    rig.intake.cancel(&job_id(1));
    tokio::time::sleep(Duration::from_secs(1)).await;
    rig.deliver_recorded(&actuator_test(2)).await;
    rig.waits(2, 1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(warnings(), 2, "{}", log.text());
}
