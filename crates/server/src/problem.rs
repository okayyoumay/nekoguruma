//! The RFC 9457 error body (`Problem` in `api/openapi.yaml`). It carries `type`, `title` and
//! `status`. It repeats no value the client sent, apart from the names a request refers to that
//! the server does not hold (`missing`).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use crate::db;
use crate::health::may_log;

/// The answer to a route's failed database work, by [`db::failure`]'s two kinds: 503 titled
/// `titles[0]` for unavailability, 500 titled `titles[1]` for a fault. The cause is logged as
/// `what`, at most once per `every` and kind, through `gates` in the same order.
pub(crate) fn database_failure(
    error: &sqlx::Error,
    what: &str,
    titles: [&'static str; 2],
    gates: [&Mutex<Option<Instant>>; 2],
    now: Instant,
    every: Duration,
) -> Problem {
    match db::failure(error) {
        db::Failure::Unavailable(cause) => {
            if may_log(gates[0], now, every) {
                tracing::warn!(error = %cause, "{what} unavailable");
            }
            Problem::new(StatusCode::SERVICE_UNAVAILABLE, titles[0])
        }
        db::Failure::Internal(cause) => {
            if may_log(gates[1], now, every) {
                tracing::error!(error = %cause, "{what} failed");
            }
            Problem::new(StatusCode::INTERNAL_SERVER_ERROR, titles[1])
        }
    }
}

/// A problem response, with a `code` when the client has to tell the case from others of the
/// same status.
#[derive(Debug)]
pub struct Problem {
    status: StatusCode,
    title: &'static str,
    code: Option<&'static str>,
    state: Option<String>,
    missing: Vec<String>,
}

impl Problem {
    pub fn new(status: StatusCode, title: &'static str) -> Problem {
        Problem {
            status,
            title,
            code: None,
            state: None,
            missing: Vec::new(),
        }
    }

    pub fn with_code(status: StatusCode, title: &'static str, code: &'static str) -> Problem {
        Problem {
            status,
            title,
            code: Some(code),
            state: None,
            missing: Vec::new(),
        }
    }
}

impl Problem {
    /// A problem that names the state of the resource the request found (the upload routes' 409).
    pub fn with_state(status: StatusCode, title: &'static str, state: String) -> Problem {
        Problem {
            status,
            title,
            code: None,
            state: Some(state),
            missing: Vec::new(),
        }
    }
}

impl Problem {
    /// A problem that lists what the request needs and the server does not hold (the document
    /// store's 409 for a plan, ADR-600), by name.
    pub fn with_missing(
        status: StatusCode,
        title: &'static str,
        code: &'static str,
        missing: Vec<String>,
    ) -> Problem {
        Problem {
            missing,
            ..Problem::with_code(status, title, code)
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({
            "type": "about:blank",
            "title": self.title,
            "status": self.status.as_u16(),
        });
        if let Some(code) = self.code {
            body["code"] = code.into();
        }
        if let Some(state) = self.state {
            body["state"] = state.into();
        }
        if !self.missing.is_empty() {
            body["missing"] = self.missing.into();
        }
        let mut response = (self.status, body.to_string()).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response
    }
}
