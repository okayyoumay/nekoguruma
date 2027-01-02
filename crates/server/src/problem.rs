//! The RFC 9457 error body (`Problem` in `api/openapi.yaml`). It carries `type`, `title` and
//! `status`. It repeats no value the client sent, apart from the names a request refers to that
//! the server does not hold (`missing`, at most [`MAX_MISSING`] of them, with their number in
//! `missingCount`).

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
    detail: Option<String>,
    missing: Vec<String>,
    /// How many names are missing, `missing` holding the first of them.
    missing_count: usize,
}

/// The most names a problem lists in `missing`.
const MAX_MISSING: usize = 100;

impl Problem {
    pub fn new(status: StatusCode, title: &'static str) -> Problem {
        Problem {
            status,
            title,
            code: None,
            state: None,
            detail: None,
            missing: Vec::new(),
            missing_count: 0,
        }
    }

    pub fn with_code(status: StatusCode, title: &'static str, code: &'static str) -> Problem {
        Problem {
            status,
            title,
            code: Some(code),
            state: None,
            detail: None,
            missing: Vec::new(),
            missing_count: 0,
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
            detail: None,
            missing: Vec::new(),
            missing_count: 0,
        }
    }
}

impl Problem {
    /// A problem that lists what the request needs and the server does not hold (the document
    /// store's 409 for a plan, ADR-600), by name: the first [`MAX_MISSING`] of `missing` in its
    /// order, and how many there are in all.
    pub fn with_missing(
        status: StatusCode,
        title: &'static str,
        code: &'static str,
        mut missing: Vec<String>,
    ) -> Problem {
        let missing_count = missing.len();
        missing.truncate(MAX_MISSING);
        Problem {
            missing,
            missing_count,
            ..Problem::with_code(status, title, code)
        }
    }
}

impl Problem {
    /// A problem that says why a stored item is refused (the offline kit mark's 422, ADR-612).
    /// `detail` comes from what the server holds, not from the request.
    pub fn with_detail(
        status: StatusCode,
        title: &'static str,
        code: &'static str,
        detail: String,
    ) -> Problem {
        Problem {
            detail: Some(detail),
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
        if let Some(detail) = self.detail {
            body["detail"] = detail.into();
        }
        if !self.missing.is_empty() {
            body["missing"] = self.missing.into();
            body["missingCount"] = self.missing_count.into();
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
