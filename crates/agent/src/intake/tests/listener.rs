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
use crate::intake::listener::MAX_BODY;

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

/// Waits until a connection to `port` is accepted, or refused when `open` is false.
async fn until_open(port: u16, open: bool) {
    for _ in 0..600 {
        if connect(port).await.is_ok() == open {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("port {port} did not come to be open: {open}");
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
        let mut stream = connect(port).await.unwrap();
        stream.write_all(text.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut answer))
            .await
            .expect("an answer in time")
            .unwrap();
        let answer = String::from_utf8(answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").expect("a head");
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_ascii_lowercase(),
            body: body.to_owned(),
        }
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

#[tokio::test]
async fn the_port_is_open_only_while_a_job_waits_and_an_approval_lets_the_job_go_on() {
    let log = Log::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish(),
    );
    let port = free_port();
    let (rig, _clock) = listening(port);
    assert!(connect(port).await.is_err(), "no job waits");

    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    until_open(port, true).await;

    let token = Token::of(1).seal(&rig.signer);
    let reply = Request::decision(port, 1, &token).send(port).await;
    assert_answer(&reply, 204, None);
    assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN));
    assert_eq!(rig.ended(1).await, ran());
    assert_eq!(rig.events(1).await, [approved(true), ran()]);
    until_open(port, false).await;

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
    until_open(port, true).await;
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
    until_open(port, true).await;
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
            agent: "0194f0a2-7c3e-7d11-8a52-000000000999",
            ..Token::of(1)
        }
        .seal(&rig.signer),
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
    until_open(port, true).await;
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
    until_open(port, true).await;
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
    until_open(port, true).await;
    clock.set(deadline);
    until_open(port, false).await;
}

#[tokio::test]
async fn the_port_closes_when_the_waiting_job_is_cancelled_or_the_agent_stops() {
    let port = free_port();
    let (rig, _clock) = listening(port);
    rig.deliver_recorded(&actuator_test(1)).await;
    until_open(port, true).await;
    rig.intake.cancel(&job_id(1));
    until_open(port, false).await;

    rig.deliver_recorded(&actuator_test(2)).await;
    until_open(port, true).await;
    rig.handle.stop();
    until_open(port, false).await;
}
