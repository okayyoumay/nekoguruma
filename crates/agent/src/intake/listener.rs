//! The loopback listener through which the browser on the agent's device gives on-site approval
//! (design 5.2, 6.3, 6.8 axis 3, 16.3; ADR-559, ADR-579).
//!
//! [`JobIntake::listen_for_decisions`] binds `127.0.0.1` on the registered port only while a job
//! waits for a decision before its start deadline, and closes it when none does, whatever the
//! control channel does. A port that cannot be bound is tried again every [`BIND_RETRY`].
//!
//! It serves plain HTTP with one route, `POST /v1/jobs/{jobId}/on-site-decision`, and one request
//! per connection. A request is judged in this order, and the first rule that applies answers:
//!
//! 1. a body over [`MAX_BODY`] bytes: 413 (400 for one that does not arrive);
//! 2. the guard of [`ngr_local_guard::decide`], with the listener's port, the server's origin as
//!    the one allowed and an `Origin` required;
//! 3. another path, or a job ID that is not a canonical UUID: 404; `OPTIONS`: the preflight's answer; another method than `POST`: 405;
//! 4. no `Ngr-Request: 1`: 403;
//! 5. a body that is not `{"token": <base64>}`: 400;
//! 6. the decision the token names (ADR-580), [`JobIntake::decide`]: 204 when it is taken, 409
//!    `NOT_WAITING` (also for a token that names another agent), 403 `TOKEN_EXPIRED` or
//!    `TOKEN_REFUSED`, 503 `UNAVAILABLE` or 500.
//!
//! Errors are problem documents as the server's. A response to the allowed origin carries the
//! CORS header that lets its page read it. The token is never logged.

use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use ngr_local_guard::{Decision as Guarded, Rules, decide};
use serde::Deserialize;
use shared_proto::{ApprovalRefusal, JobId, is_canonical_uuid};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use super::{DecideError, JobIntake};

/// The longest request body read.
pub const MAX_BODY: usize = 8 * 1024;
/// How long a port that could not be bound is left before the next try.
pub const BIND_RETRY: Duration = Duration::from_secs(3);
/// How often the listener looks at whether a job waits.
const POLL: Duration = Duration::from_millis(250);
/// How long a request's head, and then its body, may take to arrive.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// The most connections served at once; one more is closed unanswered.
const MAX_CONNECTIONS: usize = 16;
/// The request header a page of another origin can send only after a preflight.
const REQUEST_HEADER: &str = "ngr-request";

/// The listener's bounds. A test shortens them.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub(super) bind_retry: Duration,
    pub(super) read_timeout: Duration,
    pub(super) max_connections: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            bind_retry: BIND_RETRY,
            read_timeout: READ_TIMEOUT,
            max_connections: MAX_CONNECTIONS,
        }
    }
}

/// What a listener judges requests with.
struct Listener {
    intake: Arc<JobIntake>,
    port: u16,
    /// The origin of the server the agent is registered with, in canonical form.
    origin: String,
    limits: Limits,
}

/// The body of the request.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionBody {
    token: String,
}

type Answer = Response<Full<Bytes>>;

impl JobIntake {
    /// Listens on `127.0.0.1:port` for the decisions of the pages of `origin` while a job waits
    /// for one, until the intake stops (ADR-579). Needs a tokio runtime.
    pub fn listen_for_decisions(self: &Arc<Self>, port: u16, origin: String) {
        self.listen_within(port, origin, Limits::default());
    }

    /// [`JobIntake::listen_for_decisions`] with the bounds `limits`.
    pub(super) fn listen_within(self: &Arc<Self>, port: u16, origin: String, limits: Limits) {
        let listener = Arc::new(Listener {
            intake: Arc::clone(self),
            port,
            origin,
            limits,
        });
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = listener.intake.approvals.stopped() => {}
                () = listener.run() => {}
            }
        });
    }
}

impl Listener {
    fn wanted(&self) -> bool {
        self.intake.approvals.awaits_decision()
    }

    /// Opens and closes the port as jobs come to wait and stop waiting. Never returns.
    async fn run(self: &Arc<Self>) {
        let mut warned = false;
        loop {
            if !self.wanted() {
                warned = false;
                tokio::time::sleep(POLL).await;
                continue;
            }
            match TcpListener::bind((Ipv4Addr::LOCALHOST, self.port)).await {
                Ok(socket) => {
                    warned = false;
                    tracing::info!(port = self.port, "listening for on-site approval");
                    self.serve(socket).await;
                    tracing::info!(port = self.port, "no job waits; the listener is closed");
                }
                Err(error) => {
                    if !warned {
                        warned = true;
                        tracing::warn!(
                            port = self.port,
                            error = &error as &dyn std::error::Error,
                            "cannot listen for on-site approval; it is tried again while a job \
                             waits"
                        );
                    }
                    tokio::time::sleep(self.limits.bind_retry).await;
                }
            }
        }
    }

    /// Accepts connections until no job waits. A request that is being answered then is answered
    /// all the same.
    async fn serve(self: &Arc<Self>, socket: TcpListener) {
        let connections = Arc::new(Semaphore::new(self.limits.max_connections));
        let mut poll = tokio::time::interval(POLL);
        loop {
            tokio::select! {
                _ = poll.tick() => {
                    if !self.wanted() {
                        return;
                    }
                }
                accepted = socket.accept() => match accepted {
                    Ok((stream, _)) => {
                        if let Ok(permit) = Arc::clone(&connections).try_acquire_owned() {
                            let listener = Arc::clone(self);
                            tokio::spawn(async move {
                                let _permit = permit;
                                listener.connection(stream).await;
                            });
                        }
                    }
                    Err(error) => {
                        tracing::debug!(
                            error = &error as &dyn std::error::Error,
                            "a connection was not accepted"
                        );
                        tokio::time::sleep(POLL).await;
                    }
                },
            }
        }
    }

    async fn connection(self: Arc<Self>, stream: TcpStream) {
        let read_timeout = self.limits.read_timeout;
        let service = service_fn(move |request| {
            let listener = Arc::clone(&self);
            async move { Ok::<_, Infallible>(listener.respond(request).await) }
        });
        let served = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(read_timeout)
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
            .await;
        if let Err(error) = served {
            tracing::debug!(
                error = &error as &dyn std::error::Error,
                "a connection of the approval listener failed"
            );
        }
    }

    async fn respond(&self, request: Request<Incoming>) -> Answer {
        let allowed_origin = request.headers().get(header::ORIGIN).is_some_and(|origin| {
            origin
                .as_bytes()
                .eq_ignore_ascii_case(self.origin.as_bytes())
        });
        let mut answer = self.judge(request).await;
        let headers = answer.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(header::VARY, HeaderValue::from_static("origin"));
        if allowed_origin && let Ok(origin) = HeaderValue::from_str(&self.origin) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
        answer
    }

    async fn judge(&self, request: Request<Incoming>) -> Answer {
        let (parts, body) = request.into_parts();
        // Read before anything is judged: a connection closed with unread input can be reset,
        // and the answer lost with it.
        let collected = tokio::time::timeout(
            self.limits.read_timeout,
            Limited::new(body, MAX_BODY).collect(),
        );
        let body = match collected.await {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(error)) if error.is::<LengthLimitError>() => {
                return problem(StatusCode::PAYLOAD_TOO_LARGE, "The body is too large", None);
            }
            Ok(Err(_)) | Err(_) => {
                return problem(StatusCode::BAD_REQUEST, "The body did not arrive", None);
            }
        };
        let rules = Rules {
            port: self.port,
            origin: &self.origin,
            require_origin: true,
        };
        match decide(&rules, &parts.uri, &parts.headers) {
            Guarded::Pass => {}
            Guarded::Reject(status, title) => return problem(status, title, None),
            Guarded::Redirect(location) => {
                return match HeaderValue::from_str(&location) {
                    Ok(location) => {
                        let mut answer = empty(StatusCode::TEMPORARY_REDIRECT);
                        answer.headers_mut().insert(header::LOCATION, location);
                        answer
                    }
                    Err(_) => problem(StatusCode::BAD_REQUEST, ngr_local_guard::BAD_TARGET, None),
                };
            }
        }
        let Some(job_id) = parts
            .uri
            .path()
            .strip_prefix("/v1/jobs/")
            .and_then(|rest| rest.strip_suffix("/on-site-decision"))
            .filter(|job_id| is_canonical_uuid(job_id))
        else {
            return problem(StatusCode::NOT_FOUND, "No such route", None);
        };
        if parts.method == Method::OPTIONS {
            return preflight();
        }
        if parts.method != Method::POST {
            let mut answer = problem(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed", None);
            answer
                .headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("POST, OPTIONS"));
            return answer;
        }
        let mut marker = parts.headers.get_all(REQUEST_HEADER).iter();
        if !matches!((marker.next(), marker.next()), (Some(value), None) if value == "1") {
            return problem(StatusCode::FORBIDDEN, "Ngr-Request is missing", None);
        }
        // The cause is left out: it can quote the body, which holds the token.
        let Ok(body) = serde_json::from_slice::<DecisionBody>(&body) else {
            return problem(
                StatusCode::BAD_REQUEST,
                "The body is not an approval token",
                None,
            );
        };
        self.take(job_id, &body).await
    }

    /// Hands the decision to the intake and says what became of it.
    async fn take(&self, job_id: &str, body: &DecisionBody) -> Answer {
        let Ok(token) = STANDARD.decode(&body.token) else {
            tracing::info!(job_id, "an approval token that is not base64 was refused");
            return token_refused();
        };
        let outcome = self.intake.decide(&JobId(job_id.to_owned()), &token).await;
        let answer = match outcome {
            Ok(()) => empty(StatusCode::NO_CONTENT),
            // Another agent's token: where the agents of several accounts share the port, the
            // page is to ask again and reach its own agent (ADR-579).
            Err(DecideError::NotWaiting | DecideError::Refused(ApprovalRefusal::OtherAgent)) => {
                not_waiting()
            }
            Err(DecideError::Refused(ApprovalRefusal::Expired)) => problem(
                StatusCode::FORBIDDEN,
                "The approval token has expired",
                Some("TOKEN_EXPIRED"),
            ),
            Err(DecideError::Refused(_) | DecideError::BadToken(_)) => token_refused(),
            Err(DecideError::Unavailable(_)) => problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "The decision cannot be taken now",
                Some("UNAVAILABLE"),
            ),
            Err(DecideError::Uncertain(_)) => problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The decision may or may not stand",
                None,
            ),
        };
        tracing::info!(
            job_id,
            status = answer.status().as_u16(),
            "a decision request was answered"
        );
        answer
    }
}

fn empty(status: StatusCode) -> Answer {
    let mut answer = Response::new(Full::default());
    *answer.status_mut() = status;
    answer
}

/// An RFC 9457 error body, in the shape of the server's.
fn problem(status: StatusCode, title: &str, code: Option<&str>) -> Answer {
    let mut body = serde_json::json!({
        "type": "about:blank",
        "title": title,
        "status": status.as_u16(),
    });
    if let Some(code) = code {
        body["code"] = code.into();
    }
    let mut answer = Response::new(Full::new(Bytes::from(body.to_string())));
    *answer.status_mut() = status;
    answer.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    answer
}

fn not_waiting() -> Answer {
    problem(
        StatusCode::CONFLICT,
        "The job does not wait for on-site approval",
        Some("NOT_WAITING"),
    )
}

fn token_refused() -> Answer {
    problem(
        StatusCode::FORBIDDEN,
        "The approval token is refused",
        Some("TOKEN_REFUSED"),
    )
}

/// The answer to a preflight of the allowed origin: `POST` with the two headers, and no
/// credentials.
fn preflight() -> Answer {
    let mut answer = empty(StatusCode::NO_CONTENT);
    let headers = answer.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type, ngr-request"),
    );
    answer
}
